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

struct Server {
    port: u16,
    stop: oneshot::Sender<()>,
    task: JoinHandle<Result<()>>,
    apps: mpsc::UnboundedReceiver<SharedApp>,
}

/// Runs with what `configure` makes of the port it serves.
fn serve(configure: impl Fn(u16) -> Result<Config> + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (sender, apps) = mpsc::unbounded_channel();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let ended = async {
            let _ = stopped.await;
            Ok(())
        };
        run(listener, move || configure(port), move |app| drop(sender.send(app.clone())), ended).await
    });
    Server { port, stop, task, apps }
}

/// Opens an inbox stream and returns once it has begun.
fn open_stream(port: u16) -> std::net::TcpStream {
    use std::io::{BufRead, BufReader, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let request = "GET /inbox/events HTTP/1.1\r\nHost: crabwire.example.com\r\n\
                   Authorization: Bearer codex-key-0123456789-0123456789\r\n\r\n";
    stream.write_all(request.as_bytes()).unwrap();
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 200"), "{line}");
    stream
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
    let (loads, broken) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let configure = {
        let (loads, broken) = (loads.clone(), broken.clone());
        move |_| {
            loads.fetch_add(1, Ordering::SeqCst);
            if broken.load(Ordering::SeqCst) {
                return Err(config::error("broken"));
            }
            Ok(config::test_config(json!({"data_dir": data})))
        }
    };
    let Server { port, stop, task: server, apps: mut started } = serve(configure);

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

#[tokio::test(flavor = "multi_thread")]
async fn streams_opened_during_a_reload_do_not_hold_it_up() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let streams = Arc::new(std::sync::Mutex::new(vec![]));
    let opened = streams.clone();
    let loads = AtomicUsize::new(0);
    let mut server = serve(move |port| {
        // From the second load on there is an application that still answers.
        if loads.fetch_add(1, Ordering::SeqCst) > 0 {
            opened.lock().unwrap().push(open_stream(port));
        }
        Ok(config::test_config(json!({"data_dir": data})))
    });
    let first = server.apps.recv().await.unwrap();
    notices::raise(&first, RELOAD_NOTICE, "x", serde_json::Value::Null);
    let begun = std::time::Instant::now();
    config::save_block(&first, "webhook", json!({"daily_cap": 5})).unwrap();
    until("the reload", || notices::open(&first).unwrap().is_empty()).await;
    assert_eq!(streams.lock().unwrap().len(), 1);
    assert!(begun.elapsed() < Duration::from_secs(4), "{:?}", begun.elapsed());

    let port = server.port;
    let _stream = tokio::task::spawn_blocking(move || open_stream(port)).await.unwrap();
    let begun = std::time::Instant::now();
    server.stop.send(()).unwrap();
    server.task.await.unwrap().unwrap();
    assert!(begun.elapsed() < Duration::from_secs(4), "{:?}", begun.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_route_that_stops_working_does_not_stop_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().to_path_buf();
    let mut server = serve(move |_| {
        let routes = json!([{"to": "discord:channel:C1"}, {"match": {"project": "web"}, "to": "agent:codex"}]);
        Ok(config::test_config(json!({"data_dir": data, "routes": routes})))
    });
    let first = server.apps.recv().await.unwrap();
    // Until now the route was skipped because its block was off.
    notices::raise(&first, RELOAD_NOTICE, "x", serde_json::Value::Null);
    config::save_block(&first, "discord", json!({})).unwrap();
    until("the reload", || notices::open(&first).unwrap().is_empty()).await;
    answers(server.port).await;
    server.stop.send(()).unwrap();
    server.task.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_build_can_be_given_up() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = config::test_config(json!({"data_dir": dir.path()}));
    let mut build = Box::pin(Generation::build(cfg));
    assert!(futures::poll!(&mut build).is_pending());
    drop(build);
}
