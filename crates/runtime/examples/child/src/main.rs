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
        if arg == "--listen-once" {
            let listener = std::net::TcpListener::bind((
                "127.0.0.1",
                env::var("PORT").unwrap().parse::<u16>().unwrap(),
            ))?;
            println!("ordinary ready");
            let (mut socket, _) = listener.accept()?;
            let mut frame = [0; 4];
            io::Read::read_exact(&mut socket, &mut frame)?;
            io::Write::write_all(&mut socket, &frame)?;
            return Ok(());
        }
        if arg == "--check-isolation" {
            assert!(env::var_os("PORT").is_none());
            assert!(env::var_os("CHECK_NO_PREOPENS").is_none());
            let address = args.next().unwrap();
            assert_eq!(
                std::net::TcpStream::connect(address).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            let restricted = args.next().as_deref() == Some("--no-preopens");
            check_access("/demo/nested.wasm", !restricted);
            return Ok(());
        }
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
