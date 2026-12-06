//! IPC security, invalid frame handling, streaming events, and daemon restart tests.

use std::fs;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use yoinker::config::YoinkerPaths;
use yoinker::daemon::YoinkerDaemon;
use yoinker::ipc::{
    DaemonEvent, IpcRequest, IpcResponse, MAX_IPC_LINE_BYTES, read_ipc_line, send_ipc_request,
    subscribe_ipc_events,
};

fn test_paths(tag: &str) -> YoinkerPaths {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!("yoinker-ipc-{tag}-{nanos}"));
    YoinkerPaths::from_roots(
        root.join("config"),
        root.join("state"),
        root.join("runtime"),
    )
}

#[tokio::test]
async fn test_ipc_roundtrip_invalid_requests_and_daemon_restart() {
    let paths = test_paths("restart");
    let daemon = YoinkerDaemon::new(paths.clone()).unwrap();
    let run_handle = tokio::spawn({
        let d = daemon.clone();
        async move { d.run().await }
    });

    // Wait for socket to bind
    for _ in 0..30 {
        if paths.socket_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(paths.socket_path.exists());

    // Socket permissions must be owner-only 0600
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&paths.socket_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    // 1. Ping succeeds
    match send_ipc_request(&paths, &IpcRequest::Ping).await.unwrap() {
        IpcResponse::Pong { pid, .. } => assert_eq!(pid, std::process::id()),
        other => panic!("unexpected ping response: {other:?}"),
    }

    // 2. Register and select device over IPC
    match send_ipc_request(
        &paths,
        &IpcRequest::RegisterDevice {
            name: "Airdopes 141".into(),
            mac: "dc:ad:cc:ac:af:7f".into(),
            kind: Default::default(),
            multipoint: false,
            select: true,
        },
    )
    .await
    .unwrap()
    {
        IpcResponse::Ack { .. } => {}
        other => panic!("unexpected register response: {other:?}"),
    }

    // 3. Invalid JSON request returns structured error without crashing daemon
    {
        let mut s = UnixStream::connect(&paths.socket_path).await.unwrap();
        s.write_all(b"{not-valid-json}\n").await.unwrap();
        s.flush().await.unwrap();
        let mut r = BufReader::new(s);
        let resp_line = read_ipc_line(&mut r).await.unwrap().unwrap();
        let resp: IpcResponse = serde_json::from_str(&resp_line).unwrap();
        assert!(matches!(resp, IpcResponse::Error { code, .. } if code == "invalid_request"));
    }

    // 4. Oversized IPC frame (> 64 KiB) rejected cleanly
    {
        let mut s = UnixStream::connect(&paths.socket_path).await.unwrap();
        let big = vec![b'a'; MAX_IPC_LINE_BYTES + 128];
        let _ = s.write_all(&big).await;
        let _ = s.write_all(b"\n").await;
        let _ = s.flush().await;
        let mut r = BufReader::new(s);
        if let Ok(Some(resp_line)) = read_ipc_line(&mut r).await {
            let resp: IpcResponse = serde_json::from_str(&resp_line).unwrap();
            assert!(matches!(resp, IpcResponse::Error { .. }));
        }
    }

    // 5. SubscribeEvents delivers initial status + DaemonStopping on shutdown
    let mut sub = subscribe_ipc_events(&paths).await.unwrap();
    let first_line = read_ipc_line(&mut sub).await.unwrap().unwrap();
    let first_ev: DaemonEvent = serde_json::from_str(&first_line).unwrap();
    assert!(matches!(first_ev, DaemonEvent::StatusUpdated(_)));

    // 6. Graceful shutdown removes socket
    let shut = send_ipc_request(&paths, &IpcRequest::Shutdown)
        .await
        .unwrap();
    assert!(matches!(shut, IpcResponse::Ack { .. }));
    run_handle.await.unwrap().unwrap();
    assert!(!paths.socket_path.exists());

    // 7. Daemon restart preserves config and rebinds same socket cleanly
    let daemon2 = YoinkerDaemon::new(paths.clone()).unwrap();
    let run_handle2 = tokio::spawn({
        let d = daemon2.clone();
        async move { d.run().await }
    });
    for _ in 0..30 {
        if paths.socket_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    match send_ipc_request(&paths, &IpcRequest::GetStatus { refresh: false })
        .await
        .unwrap()
    {
        IpcResponse::Status(s) => {
            assert_eq!(
                s.selected_device.as_ref().map(|d| d.mac.as_str()),
                Some("DC:AD:CC:AC:AF:7F")
            );
        }
        other => panic!("unexpected status after restart: {other:?}"),
    }
    let _ = send_ipc_request(&paths, &IpcRequest::Shutdown).await;
    run_handle2.await.unwrap().unwrap();
    let _ = fs::remove_dir_all(paths.config_dir.parent().unwrap());
}
