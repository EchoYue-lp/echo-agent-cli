//! 模型和提供商配置变更。已接纳的变更持有原应用代次，调用方离开不丢失发布回执。

use super::*;

pub struct ModelConfigService<'a> {
    owner: &'a Arc<AppState>,
}
impl<'a> ModelConfigService<'a> {
    pub(super) fn new(state: &'a Arc<AppState>) -> Self {
        Self { owner: state }
    }

    /// Persist one complete config snapshot to the immutable bootstrap source.
    pub(super) fn save_app_config(
        &self,
        config: &crate::config::EkoConfig,
    ) -> std::result::Result<(), String> {
        crate::config::save_config_file(&self.owner.config.config_path, config)
    }

    /// Upsert one configured model through the sole application-owned config
    /// mutation settlement path.
    pub async fn upsert_configured_model_owned(
        &self,
        mutation: ConfiguredModelMutation,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::UpsertModel(mutation))
            .await
    }

    /// Upsert one provider and refresh the active generation when it uses the
    /// edited provider.
    pub async fn upsert_model_provider_owned(
        &self,
        mutation: ModelProviderMutation,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::UpsertProvider(mutation))
            .await
    }

    /// Resolve an id or unambiguous model selector, persist it as the default,
    /// and publish the exact prepared client to primary and pooled agents.
    pub async fn set_default_model_owned(
        &self,
        selector: impl Into<String>,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::SetDefault(selector.into()))
            .await
    }

    /// Delete a configured model. Deleting the active default is accepted only
    /// when another enabled model has passed the real client preflight.
    pub async fn delete_configured_model_owned(
        &self,
        model_id: impl Into<String>,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::DeleteModel(model_id.into()))
            .await
    }

    /// Delete a provider after all of its models have been removed.
    pub async fn delete_model_provider_owned(
        &self,
        provider_id: impl Into<String>,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        self.run_owned_model_mutation(ModelMutationRequest::DeleteProvider(provider_id.into()))
            .await
    }

    /// Serialize a broader EkoConfig edit with model mutations so a stale
    /// whole-config snapshot cannot overwrite an accepted model publication.
    /// When model runtime fields change, the active model is preflighted and
    /// republished within the same owned settlement.
    pub async fn update_app_config_owned<Update>(
        &self,
        reapply_active_model: bool,
        update: Update,
    ) -> Result<crate::config::EkoConfig, ModelMutationError>
    where
        Update: FnOnce(&mut crate::config::EkoConfig) -> Result<(), String> + Send + 'static,
    {
        self.run_owned_model_mutation(ModelMutationRequest::UpdateConfig {
            update: Box::new(update),
            reapply_active_model,
        })
        .await
        .map(|receipt| receipt.config)
    }

    /// Compare channel edits inside the existing config mutation owner, after
    /// earlier accepted publications; a preflight read alone would race.
    #[cfg(feature = "channels")]
    pub async fn update_channels_config_owned<Update>(
        &self,
        expected_revision: String,
        update: Update,
    ) -> Result<ModelMutationReceipt, ModelMutationError>
    where
        Update: FnOnce(&mut crate::config::ChannelsConfig) -> Result<(), String> + Send + 'static,
    {
        let state = Arc::clone(self.owner);
        self.run_owned_model_mutation(ModelMutationRequest::UpdateConfig {
            reapply_active_model: false,
            update: Box::new(move |config| {
                if state.config.configuration_revision() != expected_revision {
                    return Err("Channel configuration changed; reload before saving".to_string());
                }
                update(&mut config.channels)
            }),
        })
        .await
    }

    pub(super) async fn run_owned_model_mutation(
        &self,
        request: ModelMutationRequest,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        if !self
            .owner
            .config
            .model_mutation_admission_open
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ModelMutationError::ShuttingDown);
        }
        let mut owner = self.owner.config.model_mutations.lock().await;
        if !self
            .owner
            .config
            .model_mutation_admission_open
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(ModelMutationError::ShuttingDown);
        }
        if let ModelMutationOwnerLifecycle::Closed(_) = &owner.lifecycle {
            return Err(ModelMutationError::ShuttingDown);
        }
        owner.await_previous().await?;

        let state = Arc::clone(self.owner);
        #[cfg(test)]
        let abort_for_test = matches!(&request, ModelMutationRequest::AbortSettlementForTest);
        let task = tokio::spawn(async move {
            #[cfg(test)]
            if matches!(&request, ModelMutationRequest::AbortSettlementForTest) {
                return std::future::pending::<Result<ModelMutationReceipt, ModelMutationError>>()
                    .await;
            }
            state.models().apply_model_mutation_inner(request).await
        });
        #[cfg(test)]
        if abort_for_test {
            task.abort();
        }
        let settlement = async move {
            task.await
                .map_err(|error| ModelMutationError::Settlement(error.to_string()))?
        }
        .boxed()
        .shared();
        owner.lifecycle = ModelMutationOwnerLifecycle::Running(settlement.clone());
        let result = settlement.await;
        owner.lifecycle = ModelMutationOwnerLifecycle::Settled(Box::new(result.clone().map(Some)));
        result
    }

    pub(super) async fn apply_model_mutation_inner(
        &self,
        request: ModelMutationRequest,
    ) -> Result<ModelMutationReceipt, ModelMutationError> {
        let current = self.owner.config.app_config.read().await.clone();
        let active_model_id = self.owner.config.active_model_id.read().await.clone();
        let mutation = prepare_model_mutation(&current, &active_model_id, request)?;
        let next_active_runtime = if mutation.deactivated {
            None
        } else if mutation.activated {
            Some(mutation.runtime.clone().ok_or_else(|| {
                ModelMutationError::Publication(
                    "active model mutation lost its runtime candidate".to_string(),
                )
            })?)
        } else {
            resolve_active_model_runtime(&mutation.config, &active_model_id)?
        };
        let pool_session_config = match next_active_runtime.as_ref() {
            Some(runtime) => {
                crate::model_config::session_config_for_runtime(&mutation.config, runtime)
                    .map_err(ModelMutationError::Publication)?
            }
            None => mutation.config.clone(),
        };
        let _workspace_generation = self.owner.workspace.transition.write().await;
        let mut model_pools = self
            .owner
            .connection
            .pool
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        model_pools.extend(
            self.owner
                .workspace
                .runtimes
                .loaded_execution_runtimes()
                .await
                .into_iter()
                .map(|(_, runtime)| runtime.pool()),
        );
        // The process-global pool owns the primary Agent's model consumers in
        // production. Its prepared pool publication already retains the
        // primary Agent write guard, so preparing the same Agent again here
        // would wait forever on that guard. Lightweight test pools may omit
        // those consumers; retain the direct publication fallback for them.
        let primary_owned_by_global_pool = match self.owner.connection.pool.as_ref() {
            Some(pool) => pool.owns_primary_model_consumers().await,
            None => false,
        };
        let _foreground = if mutation.activated || mutation.deactivated {
            Some(
                self.owner
                    .session
                    .foreground_turns
                    .suspend_admission_if_idle()
                    .map_err(|error| ModelMutationError::Publication(error.to_string()))?,
            )
        } else {
            None
        };
        let (runtime, prepared) = if mutation.activated {
            let runtime = mutation.runtime.clone().ok_or_else(|| {
                ModelMutationError::Publication(
                    "active model mutation lost its runtime candidate".to_string(),
                )
            })?;
            let prepared = mutation.prepared.clone().ok_or_else(|| {
                ModelMutationError::Publication(
                    "active model mutation lost its prepared client".to_string(),
                )
            })?;
            (Some(runtime), Some(prepared))
        } else {
            (None, None)
        };
        let mut pool_publications = Vec::new();
        if let (Some(runtime), Some(prepared)) = (runtime.as_ref(), prepared.as_ref()) {
            for pool in &model_pools {
                pool_publications.push(
                    pool.prepare_model_publication(
                        pool_session_config.clone(),
                        runtime.clone(),
                        prepared.clone(),
                    )
                    .await
                    .map_err(ModelMutationError::Publication)?,
                );
            }
        }
        let pool_deactivation = if mutation.deactivated {
            let mut deactivations = Vec::new();
            for pool in &model_pools {
                deactivations.push(
                    pool.prepare_model_deactivation(pool_session_config.clone())
                        .await
                        .map_err(ModelMutationError::Publication)?,
                );
            }
            deactivations
        } else {
            Vec::new()
        };
        let primary_publication = if primary_owned_by_global_pool {
            None
        } else {
            match (runtime.as_ref(), prepared.as_ref()) {
                (Some(runtime), Some(prepared)) => {
                    let consumers =
                        self.owner
                            .connection
                            .model_consumers
                            .clone()
                            .ok_or_else(|| {
                                ModelMutationError::Publication(
                                    "primary model consumers are unavailable".to_string(),
                                )
                            })?;
                    Some(
                        crate::infra::prepare_agent_model_publication(
                            &self.owner.connection.agent,
                            consumers,
                            runtime,
                            prepared,
                            crate::infra::effective_token_limit(&mutation.config, Some(runtime)),
                        )
                        .await
                        .map_err(ModelMutationError::Publication)?,
                    )
                }
                _ => None,
            }
        };
        let primary_deactivation = if mutation.deactivated && !primary_owned_by_global_pool {
            let consumers = self
                .owner
                .connection
                .model_consumers
                .clone()
                .ok_or_else(|| {
                    ModelMutationError::Publication(
                        "primary model consumers are unavailable".to_string(),
                    )
                })?;
            Some(
                crate::infra::prepare_agent_model_deactivation(
                    &self.owner.connection.agent,
                    consumers,
                )
                .await,
            )
        } else {
            None
        };

        self.save_app_config(&mutation.config)
            .map_err(ModelMutationError::Persistence)?;
        // Publish only the default for future admissions. Never walk active
        // agents/runs and rewrite their captured delegation policy.
        let configuration_revision = uuid::Uuid::new_v4().to_string();
        {
            let mut config = self.owner.config.app_config.write().await;
            *config = mutation.config.clone();
            *self
                .owner
                .config
                .app_config_revision
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = configuration_revision.clone();
            self.owner
                .config
                .subagent_depth_defaults
                .publish(mutation.config.max_subagent_depth);
        }

        if let Some(publication) = primary_publication {
            publication.commit().await;
        } else if let Some(deactivation) = primary_deactivation {
            deactivation.commit().await;
        }

        for publication in pool_publications {
            publication.commit().await;
        }
        for deactivation in pool_deactivation {
            deactivation.commit().await;
        }
        if !mutation.activated && !mutation.deactivated {
            for pool in model_pools {
                pool.update_app_config(pool_session_config.clone()).await;
            }
        }

        if let Some(runtime) = runtime.as_ref() {
            *self.owner.config.active_model_id.write().await = runtime.id.clone();
            tracing::info!(
                model_id = %runtime.id,
                provider = %runtime.provider,
                model = %runtime.model,
                "active model mutation fully settled"
            );
        } else if mutation.deactivated {
            self.owner.config.active_model_id.write().await.clear();
            tracing::info!("active model removed; agent requires model configuration");
        }
        Ok(ModelMutationReceipt {
            configuration_revision,
            config: mutation.config,
            model_id: mutation.model_id,
            runtime: mutation.runtime,
            activated: mutation.activated,
            deleted: mutation.deleted,
        })
    }
}

pub(super) fn prepare_model_mutation(
    current: &crate::config::EkoConfig,
    active_model_id: &str,
    request: ModelMutationRequest,
) -> Result<PreparedModelMutation, ModelMutationError> {
    match request {
        ModelMutationRequest::UpsertModel(mutation) => {
            let mut config = current.clone();
            let active_before = resolve_active_model_runtime(current, active_model_id)?;
            let previous_default = current.model.default_model_id.clone();
            let model_id =
                crate::model_config::upsert_configured_model(&mut config, mutation.model)
                    .map_err(ModelMutationError::Validation)?;
            let became_first_default = previous_default.is_none()
                && config.model.default_model_id.as_deref() == Some(model_id.as_str());
            let updates_persisted_default = mutation.set_default
                || previous_default.as_deref() == Some(model_id.as_str())
                || became_first_default;
            if updates_persisted_default {
                crate::model_config::set_default_model(&mut config, &model_id)
                    .map_err(ModelMutationError::Validation)?;
            }
            let updates_active_model = active_before
                .as_ref()
                .is_some_and(|runtime| runtime.id == model_id);
            let activates_upserted_model =
                mutation.set_default || updates_active_model || became_first_default;
            let runtime = crate::model_config::resolve_runtime_model(&config, Some(&model_id))
                .map_err(|error| ModelMutationError::Validation(error.to_string()))?;
            let prepared = crate::infra::prepare_runtime_llm(&runtime)
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id,
                runtime: Some(runtime),
                prepared: Some(prepared),
                activated: activates_upserted_model,
                deactivated: false,
                deleted: false,
            })
        }
        ModelMutationRequest::UpsertProvider(mutation) => {
            let mut config = current.clone();
            let active_before = resolve_active_model_runtime(current, active_model_id)?;
            let mut provider = mutation.provider;
            if mutation.preserve_auth_token && provider.auth_token.is_none() {
                provider.auth_token = current
                    .model_providers
                    .get(&mutation.id)
                    .and_then(|current| current.auth_token.clone());
            }
            let provider_id =
                crate::model_config::upsert_model_provider(&mut config, &mutation.id, provider)
                    .map_err(ModelMutationError::Validation)?;
            let activated = active_before
                .as_ref()
                .is_some_and(|runtime| runtime.provider == provider_id);
            let runtime = if activated {
                let active_id = active_before
                    .as_ref()
                    .map(|runtime| runtime.id.as_str())
                    .unwrap_or_default();
                resolve_active_model_runtime(&config, active_id)?
            } else {
                None
            };
            let prepared = runtime
                .as_ref()
                .map(crate::infra::prepare_runtime_llm)
                .transpose()
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id: provider_id,
                runtime,
                prepared,
                activated,
                deactivated: false,
                deleted: false,
            })
        }
        ModelMutationRequest::SetDefault(selector) => {
            let selected = crate::model_config::resolve_runtime_model(current, Some(&selector))
                .map_err(|error| ModelMutationError::Validation(error.to_string()))?;
            let mut config = current.clone();
            let runtime = crate::model_config::set_default_model(&mut config, &selected.id)
                .map_err(ModelMutationError::Validation)?;
            let prepared = crate::infra::prepare_runtime_llm(&runtime)
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id: runtime.id.clone(),
                runtime: Some(runtime),
                prepared: Some(prepared),
                activated: true,
                deactivated: false,
                deleted: false,
            })
        }
        ModelMutationRequest::DeleteModel(model_id) => {
            let mut config = current.clone();
            match crate::model_config::delete_configured_model(&mut config, &model_id)
                .map_err(ModelMutationError::Validation)?
            {
                crate::model_config::DeleteConfiguredModelOutcome::RemovedNonDefault => {
                    if active_model_id == model_id {
                        let runtime = resolve_active_model_runtime(&config, active_model_id)?
                            .ok_or_else(|| {
                                ModelMutationError::Validation(
                                    "Deleted active model has no enabled successor".to_string(),
                                )
                            })?;
                        let prepared = crate::infra::prepare_runtime_llm(&runtime)
                            .map_err(ModelMutationError::Validation)?;
                        Ok(PreparedModelMutation {
                            config,
                            model_id,
                            runtime: Some(runtime),
                            prepared: Some(prepared),
                            activated: true,
                            deactivated: false,
                            deleted: true,
                        })
                    } else {
                        Ok(PreparedModelMutation {
                            config,
                            model_id,
                            runtime: None,
                            prepared: None,
                            activated: false,
                            deactivated: false,
                            deleted: true,
                        })
                    }
                }
                crate::model_config::DeleteConfiguredModelOutcome::ActivatedSuccessor(runtime) => {
                    let prepared = crate::infra::prepare_runtime_llm(&runtime)
                        .map_err(ModelMutationError::Validation)?;
                    Ok(PreparedModelMutation {
                        config,
                        model_id,
                        runtime: Some(*runtime),
                        prepared: Some(prepared),
                        activated: true,
                        deactivated: false,
                        deleted: true,
                    })
                }
                crate::model_config::DeleteConfiguredModelOutcome::Deactivated => {
                    Ok(PreparedModelMutation {
                        config,
                        model_id,
                        runtime: None,
                        prepared: None,
                        activated: false,
                        deactivated: true,
                        deleted: true,
                    })
                }
            }
        }
        ModelMutationRequest::DeleteProvider(provider_id) => {
            let mut config = current.clone();
            let active_before = resolve_active_model_runtime(current, active_model_id)?;
            let removes_active_model = active_before
                .as_ref()
                .is_some_and(|runtime| runtime.provider == provider_id);
            crate::model_config::delete_model_provider(&mut config, &provider_id)
                .map_err(ModelMutationError::Validation)?;
            let runtime = if removes_active_model {
                resolve_active_model_runtime(&config, active_model_id)?
            } else {
                None
            };
            if removes_active_model && runtime.is_none() {
                crate::model_config::clear_selected_model(&mut config);
            }
            let prepared = runtime
                .as_ref()
                .map(crate::infra::prepare_runtime_llm)
                .transpose()
                .map_err(ModelMutationError::Validation)?;
            Ok(PreparedModelMutation {
                config,
                model_id: provider_id,
                activated: runtime.is_some(),
                deactivated: removes_active_model && runtime.is_none(),
                runtime,
                prepared,
                deleted: true,
            })
        }
        ModelMutationRequest::UpdateConfig {
            update,
            reapply_active_model,
        } => {
            let mut config = current.clone();
            update(&mut config).map_err(ModelMutationError::Validation)?;
            let runtime = if reapply_active_model {
                resolve_active_model_runtime(&config, active_model_id)?
            } else {
                None
            };
            let prepared = runtime
                .as_ref()
                .map(crate::infra::prepare_runtime_llm)
                .transpose()
                .map_err(ModelMutationError::Validation)?;
            let model_id = runtime
                .as_ref()
                .map(|runtime| runtime.id.clone())
                .or_else(|| config.model.default_model_id.clone())
                .unwrap_or_default();
            Ok(PreparedModelMutation {
                config,
                model_id,
                runtime,
                prepared,
                activated: reapply_active_model,
                deactivated: false,
                deleted: false,
            })
        }
        #[cfg(test)]
        ModelMutationRequest::AbortSettlementForTest => Err(ModelMutationError::Settlement(
            "test-only aborted settlement reached mutation preparation".to_string(),
        )),
    }
}

fn resolve_active_model_runtime(
    config: &crate::config::EkoConfig,
    active_model_id: &str,
) -> Result<Option<crate::model_config::ModelRuntimeConfig>, ModelMutationError> {
    if !config.configured_models.iter().any(|model| model.enabled) {
        return Ok(None);
    }
    let active_is_available = config
        .configured_models
        .iter()
        .any(|model| model.id == active_model_id && model.enabled);
    let selector = if active_is_available || config.configured_models.is_empty() {
        Some(active_model_id)
    } else {
        config.model.default_model_id.as_deref()
    };
    crate::model_config::resolve_runtime_model(config, selector)
        .map(Some)
        .map_err(|error| ModelMutationError::Validation(error.to_string()))
}
