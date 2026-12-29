//! Keep the host alive while exercising worker and listener ownership.
use super::*;
use crate::{
    parse_service_manifest_yaml,
    service_state::{DesiredServiceState, ServiceStateStore},
    test_support::{TestDaemonBuilder, reserve_ephemeral_port},
};
use fungi_config::tcp_tunneling::ListeningRule;
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

#[tokio::test]
async fn failed_task_grant_releases_the_daemon_port() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let port = reserve_ephemeral_port();
    let mut config = FungiConfig::apply_from_dir(home)?;
    config.network.listen_tcp_port = port;
    config.network.relay_enabled = false;
    let result = FungiDaemon::start_with(
        DaemonArgs {
            start_with_tasks: Some("invalid".into()),
            ..Default::default()
        },
        config,
        Keypair::generate_ed25519(),
        DevicesConfig::apply_from_dir(home)?,
        TrustedDevicesConfig::in_memory(vec![]),
        DirectAddressCache::apply_from_dir(home)?,
    )
    .await;
    let Err(error) = result else {
        panic!("unexpected grant")
    };
    assert!(error.to_string().contains("missing manifest SHA-256"));
    let _listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port))?;
    Ok(())
}

async fn stage(home: &Path) -> Result<(RuntimeControl, ServiceLauncher)> {
    let launcher = home.join("launcher");
    fs::write(&launcher, "#!/bin/sh\necho $$\nexec sleep 30\n")?;
    fs::set_permissions(&launcher, fs::Permissions::from_mode(0o700))?;
    fs::write(home.join("app.wasm"), b"component")?;
    let store = home.join("services");
    let runtime = RuntimeControl::new(
        home.join("runtime"),
        launcher.clone(),
        home.into(),
        store.clone(),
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
    let id = ServiceStateStore::load(store.clone())?.local_service_id("worker")?;
    let yaml = fs::read(store.join(&id).join("service.yaml"))?;
    let request = format!(
        "{id}:{:x}:{:x}",
        Sha256::digest(yaml),
        Sha256::digest(b"component")
    );
    Ok((
        runtime,
        ServiceLauncher {
            executable: launcher,
            task_request: Some(request),
            no_task_preopens: false,
        },
    ))
}

#[tokio::test]
async fn failed_task_publication_stops_worker_and_only_removes_new_listeners() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (runtime, launcher) = stage(home).await?;
    let request = launcher.task_request.unwrap();
    let node = TestDaemonBuilder::new().build().await?;
    let services = node.daemon().services();
    let tcp = services.tcp_tunneling();
    // The first listener can register, but the second belongs to another owner.
    let existing = tcp
        .add_listening_rule(ListeningRule {
            host: "127.0.0.1".into(),
            port: 18102,
            protocol: Some(fungi_util::protocols::service_port_protocol("worker", "b")),
        })
        .await?;
    let pending = runtime.prepare_task_start(&request, home, false)?;
    let name = runtime.start_approved_task(pending).await?;
    assert!(runtime.inspect_by_name(&name).await?.status.is_running());
    let error = publish_task_service(&runtime, services, &name)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("Listening rule already exists"),
        "{error:#}"
    );
    assert!(!runtime.inspect_by_name(&name).await?.status.is_running());
    let rules = tcp.get_listening_rules();
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].0, existing);
    // The live daemon cannot discard other workers or re-enter the operation lock.
    let failure = tokio::time::timeout(
        Duration::from_secs(5),
        runtime.grant_task(&request, home, tcp),
    )
    .await?;
    assert!(failure.unwrap_err().to_string().contains("already exists"));
    assert_eq!(runtime.task_status()?, "inactive");
    assert_eq!(tcp.get_listening_rules().len(), 1);
    tcp.remove_listening_rule(&existing)?;

    runtime.grant_task(&request, home, tcp).await?;
    // A delayed ordinary stop from the previous instance cannot own this launch.
    crate::service_endpoints::sync_service_endpoint_listeners_by_name(
        &runtime, tcp, "worker", false,
    )
    .await?;
    assert_eq!(tcp.get_listening_rules().len(), 2);
    runtime.shutdown_task_worker().await?;
    assert!(tcp.get_listening_rules().is_empty());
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
async fn task_worker_ends_with_daemon_even_if_control_survives() -> Result<()> {
    for (graceful, pending_stop) in [(true, false), (false, false), (true, true), (false, true)] {
        let temp = tempfile::tempdir()?;
        let home = temp.path();
        let (_, launcher) = stage(home).await?;
        if pending_stop {
            ignore_termination(&launcher.executable)?;
        }
        let mut config = FungiConfig::apply_from_dir(home)?;
        config.network.listen_tcp_port = reserve_ephemeral_port();
        config.network.relay_enabled = false;
        let daemon = FungiDaemon::start_node(
            launcher,
            config,
            Keypair::generate_ed25519(),
            DevicesConfig::apply_from_dir(home)?,
            TrustedDevicesConfig::in_memory(vec![]),
            DirectAddressCache::apply_from_dir(home)?,
        )
        .await?;
        let control = daemon.control();
        let pid = worker_pid(home, "worker").await?;
        let tcp = control.services().tcp_tunneling();
        assert_eq!(tcp.get_listening_rules().len(), 2);
        // A suspended caller must not take the worker out of daemon supervision.
        let runtime = control.services().runtime();
        let mut stop = Box::pin(runtime.stop_by_name("worker"));
        if pending_stop {
            assert!(futures::poll!(&mut stop).is_pending());
        }
        if graceful {
            daemon.shutdown().await;
            assert!(!PathBuf::from(format!("/proc/{pid}")).exists());
        } else {
            drop(daemon);
        }
        assert!(tcp.get_listening_rules().is_empty());
        wait_reaped(pid).await?;
        drop(stop);
        assert!(
            !control
                .services()
                .runtime()
                .inspect_by_name("worker")
                .await?
                .status
                .is_running()
        );
    }
    Ok(())
}

#[tokio::test]
async fn failed_task_start_reaps_restored_workers_without_changing_running_intent() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (staging, launcher) = stage(home).await?;
    let mut plain = staging.get_service_manifest("worker").unwrap();
    plain.name = "plain".into();
    plain.permissions.tasks = false;
    let store = home.join("services");
    let mut saved = ServiceStateStore::load(store.clone())?;
    saved.upsert_service_with_local_service_id(&plain, DesiredServiceState::Running, None)?;
    let runtime = RuntimeControl::new(
        home.join("runtime"),
        launcher.executable,
        home.into(),
        store.clone(),
        vec![],
        true,
    )?;
    let guard = RestoringWorkers(Some(runtime.clone()));
    runtime.restore_persisted_state().await?;
    let pid = worker_pid(home, "plain").await?;
    drop(guard);
    wait_reaped(pid).await?;
    assert!(!runtime.inspect_by_name("plain").await?.status.is_running());
    assert_eq!(
        ServiceStateStore::load(store)?.desired_state("plain"),
        Some(DesiredServiceState::Running)
    );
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
async fn unresponsive_worker_is_killed_after_the_stop_deadline() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (runtime, launcher) = stage(home).await?;
    ignore_termination(&launcher.executable)?;
    let pending = runtime.prepare_task_start(&launcher.task_request.unwrap(), home, false)?;
    runtime.start_approved_task(pending).await?;
    let pid = worker_pid(home, "worker").await?;
    tokio::time::timeout(Duration::from_secs(5), runtime.stop_by_name("worker")).await??;
    wait_reaped(pid).await?;
    assert!(!runtime.inspect_by_name("worker").await?.status.is_running());
    Ok(())
}

#[tokio::test]
async fn online_grant_rechecks_current_mount_policy() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let home = temp.path();
    let (runtime, _) = stage(home).await?;
    let files = tempfile::tempdir()?;
    let mut manifest = runtime.get_service_manifest("worker").unwrap();
    manifest.mounts.push(crate::ServiceMount {
        host_path: files.path().into(),
        runtime_path: "/input".into(),
    });
    runtime.update_allowed_host_paths(vec![files.path().into()]);
    runtime.apply(&manifest).await?;
    let store = home.join("services");
    let id = ServiceStateStore::load(store.clone())?.local_service_id("worker")?;
    let yaml = fs::read(store.join(&id).join("service.yaml"))?;
    let request = format!(
        "{id}:{:x}:{:x}",
        Sha256::digest(yaml),
        Sha256::digest(b"component")
    );
    let node = TestDaemonBuilder::new().build().await?;
    let tcp = node.daemon().services().tcp_tunneling();
    runtime.update_allowed_host_paths(vec![]);
    let error = runtime.grant_task(&request, home, tcp).await.unwrap_err();
    assert!(
        error.to_string().contains("outside allowed roots"),
        "{error:#}"
    );
    assert_eq!(runtime.task_status()?, "inactive");
    assert!(tcp.get_listening_rules().is_empty());
    Ok(())
}
