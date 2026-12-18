//! 工作区路由 — 根据 WorkspaceKind 激活可用的外部 Skills 并注入系统提示词
//!
//! 当用户切换到特定类型的工作区时，自动配置 Agent 以适应该工作区的专业需求；
//! 只有已经安装且启用的同名 Skill 才会被激活。

use crate::conversation_input::BuiltinTaskMode;
use crate::workspace::WorkspaceKind;

impl From<&WorkspaceKind> for BuiltinTaskMode {
    fn from(kind: &WorkspaceKind) -> Self {
        match kind {
            WorkspaceKind::Medical { .. } => Self::Medical,
            WorkspaceKind::Research { .. } => Self::Research,
            WorkspaceKind::DataAnalysis { .. } => Self::DataAnalysis,
            WorkspaceKind::Code { .. } => Self::Code,
            WorkspaceKind::General => Self::General,
        }
    }
}
use echo_agent::agent::ReactAgent;
use echo_agent::llm::types::Message;

const WORKSPACE_PROFILE_PROJECTION: &str = "eko:workspace-profile";
const MEDICAL_SKILLS: &[&str] = &["evidence-medicine", "paper-search", "paper-reader"];
const RESEARCH_SKILLS: &[&str] = &["paper-search", "paper-reader"];
const DATA_SKILLS: &[&str] = &[
    "data-wrangling",
    "statistical-analysis",
    "data-visualization",
];
/// Code 工作区的行为由 `CODE_PROMPT` 保证；若用户另行安装并启用了
/// `git-workflow`，则在该工作区按需激活。
const CODE_SKILLS: &[&str] = &["git-workflow"];

/// 医学研究系统提示词增强
const MEDICAL_RESEARCH_PROMPT: &str = r#"

## Workspace Profile: Medical Research

Outcome: produce a traceable evidence synthesis that a researcher can inspect and reproduce.
- Frame answerable questions with PICO/PECO or an equivalent structure, including population, intervention or exposure, comparator, outcomes, setting, and time horizon when relevant.
- Prefer current guidelines and systematic reviews, then pivotal trials and high-quality observational evidence. Record search date, source, study design, population, effect estimate, uncertainty, and applicability.
- Separate evidence quality, recommendation strength, clinical importance, contraindications, and uncertainty. Conflicting evidence must remain visible.
- Never invent a citation or turn population evidence into an individualized diagnosis or treatment instruction. Escalate urgent safety concerns to qualified clinical care.
- Completion requires sources that directly support the material clinical claims, explicit evidence gaps, and a clear statement of applicability limits. Use only tools actually available in the current context."#;

/// 学术研究系统提示词增强
const RESEARCH_PROMPT: &str = r#"

## Workspace Profile: Academic Research

Outcome: produce a reproducible, citable answer whose claims do not exceed the evidence.
- Define the research question, scope, date range, terminology, source types, and inclusion/exclusion criteria before broad retrieval.
- Verify titles, authors, venues, dates, identifiers, and quoted findings from actual sources. Never fabricate bibliographic details or treat a search snippet as full-text evidence.
- Compare methods, datasets, baselines, statistical support, external validity, conflicting results, and limitations. Distinguish peer-reviewed work from preprints and secondary commentary.
- Label source-backed fact, synthesis, and inference separately. Preserve uncertainty and negative evidence.
- Completion requires a transparent search trail, direct support for central claims, and enough citation detail for the user to locate the sources. Use only tools actually available in the current context."#;

/// 数据分析系统提示词增强
const DATA_ANALYSIS_PROMPT: &str = r#"

## Workspace Profile: Data Analysis

Outcome: produce an auditable analysis that can be rerun from the original inputs.
- Establish provenance, schema, semantics, units, population, time grain, missingness, duplicates, outliers, joins, and sampling before modeling or charting.
- Define the question and metric before choosing a method. Check assumptions, leakage, denominator changes, multiple comparisons, and sensitivity to reasonable alternatives.
- Distinguish descriptive results, association, prediction, and causal claims. Report uncertainty and practical significance, not only a point estimate or p-value.
- Preserve raw inputs; make transformations explicit in code or a durable artifact; record parameters, row-count changes, and generated outputs.
- Completion requires reproducibility evidence, validation of key calculations, and a limitations section. Use only tools actually available in the current context."#;

/// 代码项目系统提示词增强
const CODE_PROMPT: &str = r#"

## Workspace Profile: AI Coding

Outcome: deliver a repository-native change that solves the requested behavior and is supported by verification.
- Inspect repository instructions, current diffs, architecture, call paths, tests, and local conventions before editing. Confirm whether the capability already exists.
- Prefer root-cause fixes and focused diffs. Reuse established abstractions and dependency choices; do not hide uncertainty behind broad refactors or compatibility shims.
- Protect uncommitted work. Treat concurrency, state ownership, persistence, cancellation, permissions, and failure recovery as explicit design concerns when they are in scope.
- Add or update tests in proportion to behavioral risk, then run the relevant formatter, type/build checks, tests, and feature targets required by the repository.
- Completion requires a clear change summary, exact verification evidence, and disclosure of any unverified path. Use only tools actually available in the current context."#;

impl BuiltinTaskMode {
    fn profile(self) -> (&'static [&'static str], Option<&'static str>) {
        match self {
            Self::Medical => (MEDICAL_SKILLS, Some(MEDICAL_RESEARCH_PROMPT)),
            Self::Research => (RESEARCH_SKILLS, Some(RESEARCH_PROMPT)),
            Self::DataAnalysis => (DATA_SKILLS, Some(DATA_ANALYSIS_PROMPT)),
            Self::Code => (CODE_SKILLS, Some(CODE_PROMPT)),
            Self::General => (&[], None),
        }
    }

    pub(crate) fn projection(self) -> echo_agent::compression::ContextProjection {
        echo_agent::compression::ContextProjection::replacing(
            WORKSPACE_PROFILE_PROJECTION,
            self.profile()
                .1
                .map(|prompt| Message::system(prompt.trim().to_string())),
        )
    }

    pub(crate) async fn activate_available(self, agent: &ReactAgent) {
        for skill in self.profile().0 {
            if agent.has_skill(skill) {
                activate_skill_safe(agent, skill).await;
            }
        }
    }
}

/// 工作空间默认路由与显式选择共用同一组专业提示词和可选技能。
pub async fn configure_agent_for_workspace(agent: &mut ReactAgent, kind: &WorkspaceKind) {
    let profile = BuiltinTaskMode::from(kind);
    profile.activate_available(agent).await;
    agent
        .context()
        .lock()
        .await
        .apply_projections(&[profile.projection()]);
    tracing::info!(profile = ?profile, "Workspace routing configured");
}

/// 安全地激活 Skill（忽略错误）
async fn activate_skill_safe(agent: &ReactAgent, skill_name: &str) {
    match agent.activate_skill(skill_name).await {
        Ok(_) => {
            tracing::debug!("Skill '{}' activated successfully", skill_name);
        }
        Err(e) => {
            tracing::warn!(
                skill = skill_name,
                error = %e,
                "Failed to activate skill (skill may not exist)"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use echo_agent::agent::AgentConfig;

    #[test]
    fn workspace_profiles_are_bounded_behavior_contracts() -> Result<(), String> {
        for (name, prompt) in [
            ("medical", MEDICAL_RESEARCH_PROMPT),
            ("research", RESEARCH_PROMPT),
            ("data", DATA_ANALYSIS_PROMPT),
            ("coding", CODE_PROMPT),
        ] {
            let report = crate::prompt_contract::audit_prompt(
                &crate::prompt_contract::PromptContractSpec {
                    name,
                    max_tokens: 360,
                    required_phrases: &["Outcome:", "Completion requires", "evidence"],
                    forbidden_phrases: crate::prompt_contract::DEMO_PHRASES,
                },
                prompt,
            );
            if !report.is_compliant() {
                return Err(report.summary());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn workspace_profile_replaces_without_mutating_root_prompt() {
        let mut agent = ReactAgent::new(AgentConfig::minimal("model", "agent"));
        let root_prompt = agent.config().get_system_prompt().to_string();

        configure_agent_for_workspace(&mut agent, &WorkspaceKind::Code { repo_url: None }).await;
        configure_agent_for_workspace(
            &mut agent,
            &WorkspaceKind::DataAnalysis { datasets: vec![] },
        )
        .await;

        assert_eq!(agent.config().get_system_prompt(), root_prompt);
        let context = agent.context().lock().await;
        assert!(context.has_projection(WORKSPACE_PROFILE_PROJECTION));
        let profiles: Vec<_> = context
            .messages()
            .iter()
            .filter(|message| {
                message
                    .content
                    .as_text_ref()
                    .is_some_and(|text| text.contains("## Workspace Profile:"))
            })
            .collect();
        assert_eq!(profiles.len(), 1);
        assert!(profiles.first().is_some_and(|message| {
            message
                .content
                .as_text_ref()
                .is_some_and(|text| text.contains("Data Analysis"))
        }));
        drop(context);

        configure_agent_for_workspace(&mut agent, &WorkspaceKind::General).await;
        assert!(
            !agent
                .context()
                .lock()
                .await
                .has_projection(WORKSPACE_PROFILE_PROJECTION)
        );
    }
}
