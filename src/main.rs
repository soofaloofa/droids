use droids::{cli, paths::Ctx};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    // Exit quietly when stdout goes away (`droid ps | head`), except in the daemon,
    // which must survive a closed pipe.
    let is_daemon = args.get(1).map(String::as_str) == Some("daemon")
        && args.get(2).map(String::as_str) == Some("run");
    if !is_daemon {
        // SAFETY: restoring the default disposition of SIGPIPE before any threads exist.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    std::process::exit(cli::run(&Ctx::from_env(), &args));
}
