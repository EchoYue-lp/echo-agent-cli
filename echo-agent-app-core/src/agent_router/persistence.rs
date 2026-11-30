fn inbox_dir(root: &Path, target: &AgentAddress) -> PathBuf {
    root.join("inboxes")
        .join(stable_segment(target.workspace_id.as_str()))
        .join(stable_segment(&target.conversation_id))
}

fn stable_segment(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}
