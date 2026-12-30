use super::*;
use crate::{parse_service_manifest_yaml, test_support::TestDaemonBuilder};
use fungi_config::tcp_tunneling::ListeningRule;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

async fn stage(home: &Path, tcp: &TcpTunnelingControl) -> Result<RuntimeControl> {
    let launcher = home.join("launcher");
    fs::write(&launcher, "#!/bin/sh\necho $$\nexec sleep 30\n")?;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    fs::write(home.join("app.wasm"), b"component")?;
    let store = home.join("services");
    let runtime = RuntimeControl::new(
        home.join("runtime"),
        launcher,
        home.into(),
        store,
        vec![],
        true,
    )?;
    let manifest = parse_service_manifest_yaml(
        r#"fungi: service/v1
id: worker
run:
  provider: wasmtime
  source: {file: app.wasm}
  permissions: {tasks: true}
publish:
  a: {tcp: {port: 18101}}
  b: {tcp: {port: 18102}}
"#,
        home,
        home,
    )?;
    runtime.apply(&manifest).await?;
    runtime.enable_service_tasks(tcp.clone());
    Ok(runtime)
}

#[tokio::test]
async fn publication_failure_removes_only_the_new_listeners() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let node = TestDaemonBuilder::new().build().await?;
    let tcp = node.daemon().services().tcp_tunneling();
    let runtime = stage(temp.path(), tcp).await?;
    // The first listener can register, but the second belongs to another owner.
    let existing = tcp
        .add_listening_rule(ListeningRule {
            host: "127.0.0.1".into(),
            port: 18102,
            protocol: Some(fungi_util::protocols::service_port_protocol("worker", "b")),
        })
        .await?;
    let error = runtime.start_by_name("worker").await.unwrap_err();
    assert!(error.to_string().contains("already exists"), "{error:#}");
    assert!(!runtime.inspect_by_name("worker").await?.status.is_running());
    let rules = tcp.get_listening_rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].0, existing);
    tcp.remove_listening_rule(&existing)?;
    runtime.start_by_name("worker").await?;
    assert_eq!(tcp.get_listening_rules().len(), 2);
    runtime.shutdown_service_tasks().await?;
    assert!(tcp.get_listening_rules().is_empty());
    assert!(runtime.start_by_name("worker").await.is_err());
    Ok(())
}

async fn worker_pid(home: &Path, name: &str) -> Result<u32> {
    let log = home.join("runtime/wasmtime").join(name).join("runtime.log");
    Ok(tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = fs::read_to_string(&log)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?)
}

async fn wait_reaped(pid: u32) -> Result<()> {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    tokio::time::timeout(Duration::from_secs(5), async {
        while proc.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn shutdown_reaps_worker_even_during_a_pending_stop() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let node = TestDaemonBuilder::new().build().await?;
    let tcp = node.daemon().services().tcp_tunneling();
    let runtime = stage(temp.path(), tcp).await?;
    ignore_termination(&temp.path().join("launcher"))?;
    runtime.start_by_name("worker").await?;
    let pid = worker_pid(temp.path(), "worker").await?;
    let mut stop = Box::pin(runtime.stop_by_name("worker"));
    assert!(futures::poll!(&mut stop).is_pending());
    assert!(tcp.get_listening_rules().is_empty());
    tokio::time::timeout(Duration::from_secs(5), runtime.shutdown_service_tasks()).await??;
    wait_reaped(pid).await?;
    Ok(())
}

fn ignore_termination(launcher: &Path) -> Result<()> {
    fs::write(
        launcher,
        "#!/bin/sh\ntrap '' TERM\necho $$\nexec sleep 30\n",
    )?;
    Ok(())
}

#[tokio::test]
async fn start_rechecks_current_mount_policy() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let node = TestDaemonBuilder::new().build().await?;
    let tcp = node.daemon().services().tcp_tunneling();
    let runtime = stage(temp.path(), tcp).await?;
    let files = tempfile::tempdir()?;
    let mut manifest = runtime.get_service_manifest("worker").unwrap();
    manifest.mounts.push(crate::ServiceMount {
        host_path: files.path().into(),
        runtime_path: "/input".into(),
    });
    runtime.update_allowed_host_paths(vec![files.path().into()]);
    runtime.apply(&manifest).await?;
    runtime.update_allowed_host_paths(vec![]);
    let error = runtime.start_by_name("worker").await.unwrap_err();
    assert!(
        error.to_string().contains("outside allowed roots"),
        "{error:#}"
    );
    assert!(tcp.get_listening_rules().is_empty());
    Ok(())
}

#[tokio::test]
async fn worker_limit_allows_repeat_start_and_releases_stopped_slots() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let node = TestDaemonBuilder::new().build().await?;
    let runtime = stage(temp.path(), node.daemon().services().tcp_tunneling()).await?;
    let mut worker = runtime.get_service_manifest("worker").unwrap();
    worker.ports.clear();
    worker.expose = None;
    for i in 0..5 {
        worker.name = format!("service-{i}");
        runtime.apply(&worker).await?;
        if i < 4 {
            runtime.start_by_name(&worker.name).await?;
        }
    }
    runtime.start_by_name("service-0").await?;
    let error = runtime.start_by_name("service-4").await.unwrap_err();
    assert!(error.to_string().contains("worker limit"));
    runtime.stop_by_name("service-0").await?;
    runtime.start_by_name("service-4").await?;
    runtime.shutdown_service_tasks().await?;
    Ok(())
}

#[tokio::test]
async fn explicit_runtime_mismatch_cannot_orphan_a_published_worker() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let node = TestDaemonBuilder::new().build().await?;
    let tcp = node.daemon().services().tcp_tunneling();
    let runtime = stage(temp.path(), tcp).await?;
    runtime.start_by_name("worker").await?;
    let external = crate::RuntimeKind::External;
    assert!(runtime.stop(external, "worker").await.is_err());
    assert!(runtime.remove(external, "worker").await.is_err());
    assert!(runtime.inspect_by_name("worker").await?.status.is_running());
    runtime.stop_by_name("worker").await?;
    assert!(tcp.get_listening_rules().is_empty());
    Ok(())
}

#[tokio::test]
async fn stopped_upgrade_retires_listeners_before_delayed_stop_sync() -> Result<()> {
    use crate::service_endpoints::{
        sync_applied_service_endpoint_listeners, sync_service_endpoint_listeners_by_name,
    };

    let temp = tempfile::tempdir()?;
    let node = TestDaemonBuilder::new().build().await?;
    let tcp = node.daemon().services().tcp_tunneling();
    let runtime = stage(temp.path(), tcp).await?;
    let task = runtime.get_service_manifest("worker").unwrap();
    let mut plain = task.clone();
    plain.permissions.tasks = false;
    runtime.apply(&plain).await?;
    runtime.start_by_name("worker").await?;
    sync_service_endpoint_listeners_by_name(&runtime, tcp, "worker", true).await?;
    assert_eq!(tcp.get_listening_rules().len(), 2);

    runtime.stop_by_name("worker").await?;
    let mut applied = runtime.apply(&task).await?;
    sync_applied_service_endpoint_listeners(&runtime, tcp, &mut applied).await;
    assert!(tcp.get_listening_rules().is_empty());
    runtime.start_by_name("worker").await?;
    sync_service_endpoint_listeners_by_name(&runtime, tcp, "worker", false).await?;
    assert_eq!(tcp.get_listening_rules().len(), 2);
    runtime.stop_by_name("worker").await?;
    assert!(tcp.get_listening_rules().is_empty());
    Ok(())
}
