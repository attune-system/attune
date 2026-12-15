#![cfg(target_os = "linux")]

use attune_common::workload_sandbox::WorkloadSandbox;
use std::{process::Stdio, time::Duration};
use tokio::{io::AsyncWriteExt, time::timeout};

#[tokio::test]
#[ignore = "requires Bubblewrap and Linux user/PID namespaces"]
async fn workflow_recovery_observes_the_namespaces_exit() {
    let mut workload = std::process::Command::new("/bin/sh");
    workload.args(["-c", "read -r release && test \"$release\" = finish"]);
    let (command, observation) = WorkloadSandbox::Bubblewrap
        .wrap_observed(workload, &[], None)
        .unwrap();
    let mut launcher = tokio::process::Command::from(command)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Duration::from_secs(5);
    let namespace = timeout(
        deadline,
        observation.unwrap().observe(launcher.id().unwrap()),
    )
    .await
    .expect("Bubblewrap reports its namespace before the workload starts")
    .expect("the namespace init can be identified and monitored");

    let exit = namespace.readable();
    tokio::pin!(exit);
    assert!(futures::poll!(&mut exit).is_pending());
    launcher
        .stdin
        .take()
        .unwrap()
        .write_all(b"finish\n")
        .await
        .unwrap();
    let _exit_ready = timeout(deadline, exit).await.unwrap().unwrap();
    assert!(timeout(deadline, launcher.wait())
        .await
        .unwrap()
        .unwrap()
        .success());
}
