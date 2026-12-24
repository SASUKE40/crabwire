use super::*;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};

/// Any complete HTTP answer will do; what it says belongs to other modules.
async fn answers(port: u16) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
    let mut text = String::new();
    let _ = stream.read_to_string(&mut text).await;
    assert!(text.starts_with("HTTP/1.1 "), "{text}");
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("waited too long for {what}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reloads_in_place_and_survives_bad_settings() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();

    let (loads, broken) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let configure = {
        let (loads, broken) = (loads.clone(), broken.clone());
        move || {
            loads.fetch_add(1, Ordering::SeqCst);
            if broken.load(Ordering::SeqCst) {
                return Err(config::error("broken"));
            }
            Ok(config::test_config(json!({"data_dir": data})))
        }
    };
    let (apps, mut started) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let ended = async {
            let _ = stopped.await;
            Ok(())
        };
        run(listener, configure, move |app| drop(apps.send(app.clone())), ended).await
    });

    let first = started.recv().await.unwrap();
    answers(port).await;

    broken.store(true, Ordering::SeqCst);
    config::save_block(&first, "webhook", json!({"enabled": true})).unwrap();
    until("the notice", || notices::open(&first).unwrap().iter().any(|n| n["key"] == RELOAD_NOTICE)).await;
    answers(port).await;

    broken.store(false, Ordering::SeqCst);
    config::save_block(&first, "webhook", json!({"daily_cap": 5})).unwrap();
    // The new application clears the notice in the shared database.
    until("the reload", || notices::open(&first).unwrap().is_empty()).await;
    answers(port).await;
    assert_eq!(loads.load(Ordering::SeqCst), 3);
    assert!(started.recv().await.is_none(), "announced once");

    stop.send(()).unwrap();
    server.await.unwrap().unwrap();
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err(), "the port is free again");
}

#[tokio::test]
async fn a_start_that_fails_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, "").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let configure = move || Ok(config::test_config(json!({"data_dir": file})));
    let result = run(listener, configure, |_| panic!("not started"), std::future::pending()).await;
    assert!(result.is_err());
}
