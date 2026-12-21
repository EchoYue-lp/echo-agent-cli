//! 06c：`channel_runtime::reflection_adapter_tests` 原样搬移（选择器不变）。

#[test]
fn channel_parser_and_projection_use_the_shared_contract() -> Result<(), String> {
    let parsed = crate::reflection::ReflectionCommand::parse("/reflect")
        .map_err(|error| error.to_string())?;
    assert!(parsed.is_some());
    let receipt = crate::reflection::reflection_receipt_fixture();
    let rendered = super::render_channel_reflection_receipt(&receipt);
    assert!(rendered.contains(&receipt.key));
    assert!(rendered.contains(&receipt.content_summary));
    Ok(())
}
