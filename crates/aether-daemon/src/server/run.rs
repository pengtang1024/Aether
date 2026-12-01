use crate::server::*;

pub fn run(config: DaemonConfig) -> Result<(), DaemonError> {
    // Everything that is state (lock, registry, store, settings, recovered
    // tasks) is assembled in one place, so tests can build the same state
    // without a socket; the endpoint and the threads come after it.
    let mut state = State::bootstrap(&config)?;

    let listener = Listener::bind(&config.socket)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&config.socket, fs::Permissions::from_mode(0o600))?;
    }

    // The updater sleeps before its first pass, so starting it once the
    // listener is up costs nothing and keeps bootstrap free of threads.
    if let (Some(status), Some(url), Some(key)) = (
        state.update.clone(),
        config.update_url.as_ref(),
        config.update_public_key.as_ref(),
    ) {
        spawn_update_loop(
            url.clone(),
            key.clone(),
            config.update_appimage.clone(),
            state.data_dir.clone(),
            state.settings_path.clone(),
            status,
            config.socket.clone(),
        );
    }

    let (command_tx, command_rx) = mpsc::channel::<Command>();
    start_rpc(&mut state, &config, &command_tx)?;
    let accept_tx = command_tx.clone();
    let accept_thread = thread::spawn(move || accept_loop(listener, accept_tx));
    eprintln!("aether-daemon: listening on {}", config.socket.display());
    event_loop(&mut state, command_rx, accept_thread)?;

    #[cfg(unix)]
    let _ = fs::remove_file(&config.socket);
    Ok(())
}
