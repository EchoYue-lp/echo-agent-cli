use super::*;

#[test]
fn cold_maintenance_panic_releases_the_lease_and_opening_slot()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("producer");
    let result = std::panic::catch_unwind(|| {
        RootTransactionAuthority::open_with(&root, || panic!("maintenance fixture"))
    });
    assert!(result.is_err());
    let key = canonical_root_key(&root)?;
    let registry = root_registry()
        .lock()
        .map_err(|_| "root registry poisoned")?;
    if let Some(slot) = registry.entries.get(&key) {
        let status = slot.status.lock().map_err(|_| "root slot poisoned")?;
        assert!(matches!(*status, RootSlotStatus::Vacant));
    }
    drop(registry);
    drop(RootTransactionAuthority::open(&root)?);
    Ok(())
}

#[test]
fn original_sql_producer_root_reuses_its_lease_and_keeps_held_registry_slot()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("producer");
    std::fs::create_dir_all(&root)?;
    let first = RootTransactionAuthority::open(&root)?;
    let second = RootTransactionAuthority::open(&root)?;
    assert!(first.same_authority(&second));
    assert_eq!(first.root(), std::fs::canonicalize(&root)?);
    assert_eq!(first.process_epoch(), second.process_epoch());
    assert!(RootTransactionAuthority::held_lookup_survives_prune_for_test(&root)?);
    drop(first);
    let third = RootTransactionAuthority::open(&root)?;
    assert!(second.same_authority(&third));
    Ok(())
}

#[test]
fn original_producer_reopen_waits_for_last_physical_lease_close()
-> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("producer");
    std::fs::create_dir_all(&root)?;
    let original = RootTransactionAuthority::open(&root)?;
    let epoch = original.process_epoch();
    let pause = RootTransactionAuthority::pause_next_drop_for_test(&root)?;
    let closing = std::thread::spawn(move || drop(original));
    pause.0.wait();
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let opening = std::thread::spawn(move || sent.send(RootTransactionAuthority::open(&root)));
    let first = received.recv_timeout(std::time::Duration::from_millis(50));
    let waited = matches!(&first, Err(std::sync::mpsc::RecvTimeoutError::Timeout));
    pause.1.wait();
    closing.join().map_err(|_| "original closer panicked")?;
    let reopened = match first {
        Ok(result) => result?,
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            received.recv_timeout(std::time::Duration::from_secs(1))??
        }
        Err(error) => return Err(error.into()),
    };
    opening
        .join()
        .map_err(|_| "original opener panicked")?
        .map_err(|_| "original opener reply was lost")?;
    assert_eq!(reopened.process_epoch(), epoch);
    assert!(waited, "opening escaped the original Closing authority");
    Ok(())
}
