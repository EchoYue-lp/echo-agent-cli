pub const TASK_GOAL_USAGE: &str =
    "/task-goal <expected-revision> [run-id] --reason <reason> --goal <new-goal>";
pub const SUBAGENT_MESSAGE_USAGE: &str = "/subagent-message <run-id> <session-id> <execution-id> <scope-generation> <command-id> <instruction>";
pub const SUBAGENT_FOLLOWUP_USAGE: &str = "/subagent-followup <run-id> <session-id> <execution-id> <scope-generation> <command-id> <instruction>";
pub const SUBAGENT_INTERRUPT_USAGE: &str =
    "/subagent-interrupt <run-id> <session-id> <execution-id> <scope-generation> <command-id>";
pub const SUBAGENT_WAIT_USAGE: &str =
    "/subagent-wait <run-id> <session-id> <execution-id> <scope-generation>";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRunGoalUpdate {
    pub expected_goal_revision: u64,
    pub requested_run_id: Option<String>,
    pub reason: String,
    pub new_goal: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSubagentControl {
    pub run_id: String,
    pub session_id: String,
    pub execution_id: String,
    /// 持久数据库产品代际；不是宿主当前窗口generation。
    pub scope_generation: String,
    pub command_id: Option<String>,
    pub instruction: Option<String>,
}

pub fn parse_subagent_control_args(
    args: &[&str],
    usage: &str,
    instruction_required: bool,
) -> Result<ParsedSubagentControl, String> {
    let mut parsed = parse_subagent_target_args(args, usage)?;
    parsed.command_id = Some(required_arg(args, 4, usage)?.to_owned());
    let instruction = args
        .get(5..)
        .unwrap_or_default()
        .join(" ")
        .trim()
        .to_owned();
    if instruction_required == instruction.is_empty() {
        return Err(format!("Usage: {usage}"));
    }
    parsed.instruction = instruction_required.then_some(instruction);
    Ok(parsed)
}

pub fn parse_subagent_wait_args(args: &[&str]) -> Result<ParsedSubagentControl, String> {
    if args.len() != 4 {
        return Err(format!("Usage: {SUBAGENT_WAIT_USAGE}"));
    }
    parse_subagent_target_args(args, SUBAGENT_WAIT_USAGE)
}

fn parse_subagent_target_args(args: &[&str], usage: &str) -> Result<ParsedSubagentControl, String> {
    let mut fields = Vec::new();
    for index in 0..4 {
        let value = required_arg(args, index, usage)?;
        if value.contains('\0') || value.chars().count() > 512 {
            return Err("ordinary invocation control identity exceeds its bound".into());
        }
        fields.push(value.to_owned());
    }
    let mut fields = fields.into_iter();
    let mut next = || fields.next().ok_or_else(|| format!("Usage: {usage}"));
    Ok(ParsedSubagentControl {
        run_id: next()?,
        session_id: next()?,
        execution_id: next()?,
        scope_generation: next()?,
        command_id: None,
        instruction: None,
    })
}

fn required_arg<'a>(args: &'a [&str], index: usize, usage: &str) -> Result<&'a str, String> {
    args.get(index)
        .copied()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("Usage: {usage}"))
}

pub fn parse_run_goal_update_args(args: &[&str]) -> Result<ParsedRunGoalUpdate, String> {
    let revision = args
        .first()
        .ok_or_else(|| format!("Usage: {TASK_GOAL_USAGE}"))?
        .parse::<u64>()
        .map_err(|error| format!("invalid expected Goal revision: {error}"))?;
    if revision == 0 {
        return Err("expected Goal revision must be positive".to_string());
    }

    let mut cursor = 1;
    let requested_run_id = match args.get(cursor).copied() {
        Some("--reason") => None,
        Some(run_id) if !run_id.starts_with("--") => {
            cursor = cursor.saturating_add(1);
            Some(run_id.to_string())
        }
        _ => return Err(format!("Usage: {TASK_GOAL_USAGE}")),
    };
    if args.get(cursor).copied() != Some("--reason") {
        return Err(format!("Usage: {TASK_GOAL_USAGE}"));
    }
    cursor = cursor.saturating_add(1);
    let goal_marker = args
        .iter()
        .enumerate()
        .skip(cursor)
        .find_map(|(index, value)| (*value == "--goal").then_some(index))
        .ok_or_else(|| format!("Usage: {TASK_GOAL_USAGE}"))?;
    let reason = args.get(cursor..goal_marker).unwrap_or_default().join(" ");
    let new_goal = args
        .get(goal_marker.saturating_add(1)..)
        .unwrap_or_default()
        .join(" ");
    if reason.trim().is_empty() || new_goal.trim().is_empty() {
        return Err(format!("Usage: {TASK_GOAL_USAGE}"));
    }
    Ok(ParsedRunGoalUpdate {
        expected_goal_revision: revision,
        requested_run_id,
        reason,
        new_goal,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_current_and_explicit_run_goal_updates() -> Result<(), String> {
        let current = parse_run_goal_update_args(&[
            "2", "--reason", "scope", "changed", "--goal", "finish", "M0",
        ])?;
        assert_eq!(current.expected_goal_revision, 2);
        assert_eq!(current.requested_run_id, None);
        assert_eq!(current.reason, "scope changed");
        assert_eq!(current.new_goal, "finish M0");

        let explicit = parse_run_goal_update_args(&[
            "7",
            "run-1",
            "--reason",
            "user",
            "correction",
            "--goal",
            "new",
            "target",
        ])?;
        assert_eq!(explicit.requested_run_id.as_deref(), Some("run-1"));
        assert_eq!(explicit.reason, "user correction");
        assert_eq!(explicit.new_goal, "new target");
        Ok(())
    }

    #[test]
    fn rejects_incomplete_or_zero_revision_goal_updates() {
        assert!(parse_run_goal_update_args(&[]).is_err());
        assert!(parse_run_goal_update_args(&["0", "--reason", "x", "--goal", "y"]).is_err());
        assert!(parse_run_goal_update_args(&["1", "--reason", "x"]).is_err());
        assert!(parse_run_goal_update_args(&["1", "--reason", "--goal", "y"]).is_err());
    }

    #[test]
    fn parses_exact_ordinary_invocation_control_identity_and_instruction() -> Result<(), String> {
        let parsed = parse_subagent_control_args(
            &[
                "run-1",
                "session-1",
                "execution-1",
                "db-product-generation",
                "command-1",
                "inspect",
                "the",
                "diff",
            ],
            SUBAGENT_MESSAGE_USAGE,
            true,
        )?;
        assert_eq!(parsed.run_id, "run-1");
        assert_eq!(parsed.session_id, "session-1");
        assert_eq!(parsed.execution_id, "execution-1");
        assert_eq!(parsed.scope_generation, "db-product-generation");
        assert_eq!(parsed.command_id.as_deref(), Some("command-1"));
        assert_eq!(parsed.instruction.as_deref(), Some("inspect the diff"));
        assert!(
            parse_subagent_wait_args(&[
                "run-1",
                "session-1",
                "execution-1",
                "db-product-generation"
            ])?
            .command_id
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn ordinary_interrupt_rejects_extra_instruction_or_missing_source_identity() {
        assert!(
            parse_subagent_control_args(
                &["r", "s", "e", "g", "c", "extra"],
                SUBAGENT_INTERRUPT_USAGE,
                false
            )
            .is_err()
        );
        assert!(
            parse_subagent_control_args(&["r", "s", "e", "g"], SUBAGENT_INTERRUPT_USAGE, false)
                .is_err()
        );
        assert!(parse_subagent_wait_args(&["r", "s", "e"]).is_err());
        assert!(
            parse_subagent_control_args(&["r", "s", "e", "g", "c"], SUBAGENT_MESSAGE_USAGE, true)
                .is_err()
        );
    }
}
