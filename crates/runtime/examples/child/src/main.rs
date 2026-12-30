use std::{env, fs, io, path::Path};

fn check_access(file: &str, allowed: bool) {
    assert_eq!(fs::File::open(file).is_ok(), allowed);
    assert_eq!(
        fs::read_dir(Path::new(file).parent().unwrap()).is_ok(),
        allowed
    );
    // Probe write access without truncating or creating a file.
    assert_eq!(
        fs::OpenOptions::new().write(true).open(file).is_ok(),
        allowed
    );
}

fn main() -> io::Result<()> {
    let mut args = env::args();
    let program = args.next().unwrap_or_default();
    if let Some(arg) = args.next() {
        if arg == "--check-no-preopens" {
            assert!(env::vars_os().next().is_none());
            assert!(fs::File::open("input.txt").is_err());
            check_access(&program, false);
            check_access("/data/input.txt", false);
            return Ok(());
        }
        if arg == "--read" {
            assert!(env::var_os("PARENT_ONLY").is_none());
            let text = std::fs::read_to_string("/data/input.txt")?;
            print!("{text}");
            return Ok(());
        }
        #[cfg(target_arch = "wasm32")]
        if arg == "--trap" {
            core::arch::wasm32::unreachable();
        }
        if arg == "--fail" {
            eprintln!("child error");
            std::process::exit(7);
        }
        println!("{program} {arg}");
    } else {
        io::copy(&mut io::stdin().lock(), &mut io::stdout().lock())?;
    }
    Ok(())
}
