use std::{env, io};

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
            let address = args.next().unwrap();
            assert_eq!(
                std::net::TcpStream::connect(address).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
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
