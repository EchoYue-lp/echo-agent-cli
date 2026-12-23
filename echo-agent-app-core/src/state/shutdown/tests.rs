use super::*;
use std::sync::{Arc, Mutex};

#[tokio::test]
async fn shutdown_order_is_two_phase_and_never_skips_a_later_owner() {
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let mut owner = ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());

    let begin_order = Arc::clone(&order);
    let join_order = Arc::clone(&order);
    owner.track_external_owner(
        "first",
        move || {
            begin_order.lock().unwrap().push("begin:first");
            Ok(())
        },
        async move {
            join_order.lock().unwrap().push("join:first");
            Ok(())
        },
    );

    let begin_order = Arc::clone(&order);
    let join_order = Arc::clone(&order);
    owner.track_external_owner(
        "failing",
        move || {
            begin_order.lock().unwrap().push("begin:failing");
            Err("injected begin failure".to_string())
        },
        async move {
            join_order.lock().unwrap().push("join:failing");
            Err("injected join failure".to_string())
        },
    );

    let begin_order = Arc::clone(&order);
    let join_order = Arc::clone(&order);
    owner.track_external_owner(
        "last",
        move || {
            begin_order.lock().unwrap().push("begin:last");
            Ok(())
        },
        async move {
            join_order.lock().unwrap().push("join:last");
            Ok(())
        },
    );

    let receipt = owner.begin_shutdown(ApplicationLifecycleReason::Shutdown, None);
    let begins: [&str; 3] = ["begin:first", "begin:failing", "begin:last"];
    assert_eq!(
        order.lock().unwrap().as_slice(),
        begins.as_slice(),
        "phase one must begin every external owner without awaiting any join"
    );
    assert_eq!(receipt.failures.len(), 1);
    assert_eq!(receipt.failures[0].owner, "failing");

    let receipt = owner.join(receipt).await;
    let phased: [&str; 6] = [
        "begin:first",
        "begin:failing",
        "begin:last",
        "join:first",
        "join:failing",
        "join:last",
    ];
    assert_eq!(
        order.lock().unwrap().as_slice(),
        phased.as_slice(),
        "a failed owner must not skip later joins"
    );
    assert_eq!(receipt.failures.len(), 2);
    assert!(receipt.continuation.is_none());
}
