async fn plugin_mutation_receipt(
    authority_scope: String,
    authority: &Arc<crate::plugin_runtime::PluginRuntimeService>,
    plugin_id: Option<String>,
    entry: Option<echo_agent::plugin::PluginEntry>,
    summary: crate::plugin_runtime::ReloadSummary,
    target_receipts: Vec<PluginTargetGenerationReceipt>,
) -> PluginMutationReceipt {
    let active_theme = authority.active_theme().await;
    let themes = authority.themes().await;
    let active_output_style = authority.active_output_style().await;
    let styles = authority.output_styles().await;
    let status = if !summary.errors.is_empty()
        || target_receipts
            .iter()
            .any(|target| target.status == PluginTargetSettlementStatus::Degraded)
    {
        PluginSettlementStatus::Degraded
    } else {
        PluginSettlementStatus::Settled
    };
    PluginMutationReceipt {
        theme: PluginThemeSnapshot {
            authority_scope: authority_scope.clone(),
            active: active_theme,
            themes,
        },
        output_style: PluginOutputStyleSnapshot {
            authority_scope: authority_scope.clone(),
            active: active_output_style,
            styles,
        },
        authority_scope,
        status,
        plugin_id,
        entry,
        summary,
        target_receipts,
    }
}

fn captured_targets_include_authority(
    targets: &ExtensionRuntimeTargets,
    authority: &Arc<crate::plugin_runtime::PluginRuntimeService>,
) -> bool {
    targets
        .iter()
        .any(|target| Arc::ptr_eq(&target.plugin_runtime(), authority))
}

async fn settle_captured_plugin_targets(
    targets: &ExtensionRuntimeTargets,
    authority: &Arc<crate::plugin_runtime::PluginRuntimeService>,
    summary: &mut crate::plugin_runtime::ReloadSummary,
) -> Vec<PluginTargetGenerationReceipt> {
    let mut receipts = Vec::new();
    for target in targets.iter() {
        let runtime = target.plugin_runtime();
        let is_authority = Arc::ptr_eq(authority, &runtime);
        let settlement = if is_authority {
            Ok(summary.errors.clone())
        } else {
            runtime.reload().await.map(|follower| follower.errors)
        };
        let previous = target.prepared_generation_identity().to_string();
        let candidate = runtime.prepared_generation_identity().await;
        let (committed, diagnostics) = match settlement {
            Ok(diagnostics) => (true, diagnostics),
            Err(error) => (false, vec![error.to_string()]),
        };
        let status = if committed && diagnostics.is_empty() {
            PluginTargetSettlementStatus::Settled
        } else {
            if !is_authority {
                summary.errors.extend(
                    diagnostics
                        .iter()
                        .map(|error| format!("plugin host {}: {error}", target.scope())),
                );
            }
            PluginTargetSettlementStatus::Degraded
        };
        receipts.push(PluginTargetGenerationReceipt {
            target: target.scope().to_string(),
            workspace_generation: target.workspace_generation().to_string(),
            previous_prepared_generation: previous,
            candidate_prepared_generation: Some(candidate),
            status,
            diagnostics,
        });
    }
    receipts
}

#[cfg(test)]
async fn promote_curated_skill_artifact(
    echo_agent_dir: PathBuf,
    name: &str,
) -> Result<crate::evolution::skill_lifecycle::SkillActivationArtifact, String> {
    let database = crate::state::sqlite::open_global_database_in(&echo_agent_dir)
        .map_err(|e| e.to_string())?;
    let authority = crate::evolution::review_integration::skill_mutation_authority_with_database(
        &database,
        &echo_agent_dir,
    )
    .map_err(|e| e.to_string())?;
    crate::evolution::skill_lifecycle::activate_curated_skill_artifact(
        echo_agent_dir,
        name,
        authority,
    )
    .await
}

fn user_skill_source(name: &str) -> String {
    format!("{USER_SKILL_SOURCE_PREFIX}{name}")
}
