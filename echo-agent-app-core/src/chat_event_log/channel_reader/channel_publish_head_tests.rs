use super::*;
#[test]
fn live_reader_does_not_cross_the_published_callback_head() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let log = ChatEventLog::open(temp.path(), Default::default())?;
    let mut read = log.channel_reader("workspace", Some("conversation"), "root")?;
    for _ in 0..5 {
        log.append(
            "workspace",
            Some("conversation"),
            "root",
            ChatDriverEvent::TurnStatus {
                status: "running".into(),
            },
        )?;
    }
    assert_eq!(read.read_batch_through(1)?.len(), 1);
    assert_eq!(read.position(), 1);
    assert!(read.read_batch_through(1)?.is_empty());
    assert_eq!(read.position(), 1);
    assert_eq!(read.read_batch_through(3)?.len(), 2);
    assert_eq!(read.position(), 3);
    assert_eq!(read.read_batch_through(5)?.len(), 2);
    assert_eq!(read.position(), 5);
    Ok(())
}
