use super::*;
use std::fs as host;
use wasmtime_wasi::{FsPerms, WasiCtx};

#[test]
fn loader_uses_the_most_specific_wasi_preopen() -> Result<()> {
    let mut wasi = WasiCtx::builder();
    wasi.preopened_dir("src", "/", FsPerms::ReadOnly)?;
    wasi.preopened_dir(".", "demo", FsPerms::ReadOnly)?;
    let loader = Loader::new(wasi.build().filesystem())?;
    assert!(loader.open("/lib.rs").is_ok());
    assert!(loader.open("/demo/Cargo.toml").is_ok());
    assert!(matches!(
        loader.open("/demo/lib.rs"),
        Err(SpawnError::NotFound)
    ));
    assert!(matches!(
        loader.open("/demo-other/Cargo.toml"),
        Err(SpawnError::NotFound)
    ));
    Ok(())
}

#[test]
fn duplicate_guest_paths_are_ambiguous() -> Result<()> {
    let mut wasi = WasiCtx::builder();
    wasi.preopened_dir(".", "/demo", FsPerms::ReadOnly)?;
    wasi.preopened_dir("src", "demo/", FsPerms::ReadOnly)?;
    assert!(Loader::new(wasi.build().filesystem()).is_err());
    Ok(())
}

fn fixture() -> (tempfile::TempDir, Loader) {
    let dir = tempfile::tempdir().unwrap();
    let mut wasi = WasiCtx::builder();
    wasi.preopened_dir(dir.path(), "/bin", FsPerms::ReadOnly)
        .unwrap();
    (dir, Loader::new(wasi.build().filesystem()).unwrap())
}

// Returns 'initial' on the first call, then fails if the instance is reused.
fn command(initial: u8, id: u8) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(component
        (core module $m
            (global $state (mut i32) (i32.const {initial}))
            (func (export "run") (result i32)
                i32.const {id} drop global.get $state i32.const 1 global.set $state))
        (core instance $i (instantiate $m))
        (func $run (result (result)) (canon lift (core func $i "run")))
        (instance (export "wasi:cli/run@0.2.0") (export "run" (func $run))))"#
    ))
    .unwrap()
}

#[tokio::test]
async fn reuse_by_content_with_fresh_instances_and_current_bytes() -> Result<()> {
    let (dir, mut loader) = fixture();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    let bytes = command(0, 0);
    host::write(&a, &bytes)?;
    host::write(&b, &bytes)?;
    let first = loader.prepare("/bin/a").unwrap();
    for path in ["/bin/a", "/bin/b"] {
        let hit = loader.prepare(path).unwrap();
        assert_eq!(first.image_start(), hit.image_start());
        assert_eq!(hit.run(WasiCtx::builder().build()).await?, 0);
    }

    let (other, mut second_parent) = fixture();
    host::write(other.path().join("a"), bytes.as_slice())?;
    let separate = second_parent.prepare("/bin/a").unwrap();
    assert_ne!(first.image_start(), separate.image_start());

    let replacement = command(1, 0);
    assert_eq!(replacement.len(), bytes.len());
    host::write(&a, replacement)?;
    let changed = loader.prepare("/bin/a").unwrap();
    assert_ne!(first.image_start(), changed.image_start());
    assert_eq!(changed.run(WasiCtx::builder().build()).await?, 1);
    assert_eq!(first.run(WasiCtx::builder().build()).await?, 0);

    host::write(&a, b"invalid")?;
    assert!(matches!(
        loader.prepare("/bin/a"),
        Err(SpawnError::InvalidExecutable)
    ));
    host::remove_file(&a)?;
    assert!(matches!(
        loader.prepare("/bin/a"),
        Err(SpawnError::NotFound)
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn a_cached_command_cannot_follow_a_replacement_outside_its_grant() -> Result<()> {
    let (dir, mut loader) = fixture();
    let file = dir.path().join("a");
    let outside = tempfile::tempdir().unwrap();
    host::write(&file, command(0, 0))?;
    loader.prepare("/bin/a").unwrap();
    let target = outside.path().join("same");
    host::write(&target, command(0, 0))?;
    host::remove_file(&file)?;
    std::os::unix::fs::symlink(target, file)?;
    assert!(matches!(
        loader.prepare("/bin/a"),
        Err(SpawnError::PermissionDenied)
    ));
    Ok(())
}

#[tokio::test]
async fn hits_refresh_recency_and_evicted_commands_can_still_run() -> Result<()> {
    let (dir, mut loader) = fixture();
    for id in 0..5 {
        host::write(dir.path().join(id.to_string()), command(0, id))?;
    }
    // Keep the original images alive so their addresses cannot be recycled.
    let first = loader.prepare("/bin/0").unwrap();
    let second = loader.prepare("/bin/1").unwrap();
    loader.prepare("/bin/2").unwrap();
    loader.prepare("/bin/3").unwrap();
    let load = |loader: &mut Loader, path| loader.prepare(path).unwrap().image_start();
    assert_eq!(load(&mut loader, "/bin/0"), first.image_start());
    loader.prepare("/bin/4").unwrap();
    assert_eq!(load(&mut loader, "/bin/0"), first.image_start());
    assert_ne!(load(&mut loader, "/bin/1"), second.image_start());
    assert_eq!(second.run(WasiCtx::builder().build()).await?, 0);
    Ok(())
}
