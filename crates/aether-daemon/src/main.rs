fn main() -> std::process::ExitCode {
    use aether_daemon::{run, DaemonConfig};
    use std::path::PathBuf;

    let args = std::env::args().skip(1).collect::<Vec<_>>();
    if args.iter().any(|arg| arg == "--help" || arg == "-h") {
        print!(concat!(
            "aether-daemon ",
            env!("CARGO_PKG_VERSION"),
            "\n\n",
            "Usage: aether-daemon [OPTIONS]\n\n",
            "Options:\n",
            "  --download-dir <DIR>      default download directory\n",
            "  --plugins <DIR>           plugin package directory\n",
            "  --socket <PATH>           unix socket path\n",
            "  --rpc-listen <ADDR>       also serve JSON-RPC (and aria2) here\n",
            "  --proxy <URL>             proxy for all transfers\n",
            "  --pac-url <URL>           PAC script URL\n",
            "  --update-url <URL>        app/plugin update manifest\n",
            "  --update-key <BASE64>     Ed25519 update signing key (standard base64, 32-byte key)\n",
            "  --update-appimage <PATH>  AppImage to replace on update\n",
            "  --version                 print the version and exit\n",
            "  --help                    print this help and exit\n",
        ));
        return std::process::ExitCode::SUCCESS;
    }
    if args.iter().any(|arg| arg == "--version") {
        println!("aether-daemon {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    let mut config = DaemonConfig::default();
    if let Some(index) = args.iter().position(|arg| arg == "--download-dir") {
        if let Some(value) = args.get(index + 1) {
            config.download_dir = PathBuf::from(value);
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--plugins") {
        if let Some(value) = args.get(index + 1) {
            config.plugins_dir = PathBuf::from(value);
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--socket") {
        if let Some(value) = args.get(index + 1) {
            config.socket = PathBuf::from(value);
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--proxy") {
        if let Some(value) = args.get(index + 1) {
            config.proxy = Some(value.clone());
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--pac-url") {
        if let Some(value) = args.get(index + 1) {
            config.pac_url = Some(value.clone());
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--update-url") {
        if let Some(value) = args.get(index + 1) {
            config.update_url = Some(value.clone());
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--update-key") {
        if let Some(value) = args.get(index + 1) {
            config.update_public_key = Some(value.clone());
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--update-appimage") {
        if let Some(value) = args.get(index + 1) {
            config.update_appimage = Some(PathBuf::from(value));
        }
    }
    if let Some(index) = args.iter().position(|arg| arg == "--rpc-listen") {
        if let Some(value) = args.get(index + 1) {
            config.rpc_listen = Some(value.clone());
        }
    }
    match run(config) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        // A second instance is not a failure: systemd restarts on failure only,
        // so reporting success stops the restart loop against a live daemon.
        Err(aether_daemon::DaemonError::AlreadyRunning) => {
            eprintln!("aether-daemon: daemon is already running");
            std::process::ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("aether-daemon: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
