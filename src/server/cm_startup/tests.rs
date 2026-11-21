use super::*;
use std::{
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

const HELPER: &str = "server::cm_startup::tests::cm_fixture";
const SECOND_HOST: &str = "server::cm_startup::tests::second_host_fixture";
const PIPE_ENV: &str = "MDESK_TEST_CM_POSTFIX";
const WARMUP_ENV: &str = "MDESK_TEST_CM_WARMUP";

// Run a real listener in a child so the production executable-identity check
// and process-exit notification both participate. Never open the live CM pipe.
#[test]
#[ignore]
fn cm_fixture() {
    let postfix = std::env::var(PIPE_ENV).unwrap();
    assert!(postfix.starts_with("_cm_test_"));
    let warmup = std::env::var(WARMUP_ENV).unwrap();
    if warmup == "exit" {
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tokio::time::sleep(Duration::from_secs(warmup.parse().unwrap())).await;
        let mut incoming = ipc::new_listener(&postfix).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            for _ in 0..2 {
                let socket = incoming.next().await.unwrap().unwrap();
                let mut pipe = ipc::Connection::new(socket);
                let msg = pipe.next().await.unwrap().unwrap();
                pipe.send(&msg).await.unwrap();
            }
        })
        .await
        .unwrap();
    });
}

#[test]
#[ignore]
fn second_host_fixture() {
    let postfix = std::env::var(PIPE_ENV).unwrap();
    assert!(postfix.starts_with("_cm_test_"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let launches = Arc::new(AtomicUsize::new(0));
            let observed = launches.clone();
            let mut pipe = tokio::time::timeout(
                Duration::from_secs(30),
                connect_with(3, &postfix, move || {
                    observed.fetch_add(1, Ordering::SeqCst);
                    bail!("a second host tried to launch the pending CM")
                }),
            )
            .await
            .unwrap()
            .unwrap();
            pipe.send(&ipc::Data::ClickTime(3)).await.unwrap();
            assert!(matches!(
                pipe.next().await.unwrap(),
                Some(ipc::Data::ClickTime(3))
            ));
            assert_eq!(launches.load(Ordering::SeqCst), 0);
        });
}

async fn exercise(delay: &'static str, fail_first: bool) {
    let postfix = format!("_cm_test_{}_{}", std::process::id(), delay);
    let launches = Arc::new(AtomicUsize::new(0));
    let launch = {
        let launches = launches.clone();
        let postfix = postfix.clone();
        move || {
            let first = launches.fetch_add(1, Ordering::SeqCst) == 0;
            let warmup = if fail_first && first { "exit" } else { delay };
            let child = Command::new(std::env::current_exe()?)
                .args(["--ignored", "--exact", HELPER])
                .env(PIPE_ENV, &postfix)
                .env(WARMUP_ENV, warmup)
                .stdout(Stdio::null())
                .spawn()?;
            Ok(child.into())
        }
    };
    let exchange = |id: i64| {
        let launch = launch.clone();
        let postfix = postfix.clone();
        async move {
            let mut pipe = connect_with(id as i32, &postfix, launch).await.unwrap();
            pipe.send(&ipc::Data::ClickTime(id)).await.unwrap();
            assert!(
                matches!(pipe.next().await.unwrap(), Some(ipc::Data::ClickTime(reply)) if reply == id)
            );
        }
    };
    tokio::time::timeout(Duration::from_secs(40), async {
        if !fail_first {
            // Drop the initiating viewer while its CM is still loading.
            let first = tokio::spawn(exchange(1));
            while launches.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            first.abort();
            assert!(first.await.unwrap_err().is_cancelled());
            let mut second_host = Command::new(std::env::current_exe().unwrap())
                .args(["--ignored", "--exact", SECOND_HOST])
                .env(PIPE_ENV, &postfix)
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let status = tokio::task::spawn_blocking(move || second_host.wait().unwrap());
            let (_, status) = tokio::join!(exchange(2), status);
            assert!(status.unwrap().success());
        } else {
            tokio::join!(exchange(2), exchange(3));
        }
    })
    .await
    .unwrap();
    assert_eq!(
        launches.load(Ordering::SeqCst),
        if fail_first { 2 } else { 1 }
    );
}

#[tokio::test]
async fn slow_cm_is_shared_across_disconnect_and_simultaneous_viewers() {
    exercise("14", false).await;
}

#[tokio::test]
async fn dead_cm_is_replaced_once_for_waiting_viewers() {
    exercise("0", true).await;
}
