#[cfg(windows)]
mod windows {
    use agentsight_capture_core::runners::WindowsEtwProcessRunner;
    use agentsight_capture_core::{Event, Runner};
    use futures::StreamExt;
    use std::fs::{self, File, OpenOptions};
    use std::io::Write;
    use std::net::{TcpListener, TcpStream, UdpSocket};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;
    use tokio::time::{Instant, sleep, timeout};

    const START_DELAY: Duration = Duration::from_millis(1_500);
    const CHILD_LIFETIME: Duration = Duration::from_millis(1_000);
    const ROOT_EXIT_GRACE: Duration = Duration::from_millis(800);
    const CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);

    type SmokeResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    pub async fn run(with_network: bool, with_file: bool) -> SmokeResult {
        let _temp_dir;
        let file_dir = if with_file {
            let dir = tempfile::tempdir()?;
            fs::write(
                dir.path().join("readonly_probe.txt"),
                b"agentsight-etw-readonly-probe",
            )?;
            let path = dir.path().to_path_buf();
            _temp_dir = Some(dir);
            Some(path)
        } else {
            _temp_dir = None;
            None
        };

        let current_exe = std::env::current_exe()?;
        let mut cmd = Command::new(&current_exe);
        cmd.arg("--target-root");
        if with_network {
            cmd.arg("--with-network");
        }
        if let Some(dir) = &file_dir {
            cmd.arg("--with-file");
            cmd.arg("--file-dir");
            cmd.arg(dir);
        }
        let mut target = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;
        let root_pid = target.id();
        println!(
            "SMOKE target_root_pid={root_pid} with_network={with_network} with_file={with_file}"
        );

        sleep(Duration::from_millis(300)).await;
        let result = capture(&root_pid, with_network, with_file).await;
        if result.is_err() {
            let _ = target.kill();
        }
        let status = target.wait()?;
        println!("SMOKE target_exit={status}");
        result
    }

    async fn capture(root_pid: &u32, with_network: bool, with_file: bool) -> SmokeResult {
        let mut stream = WindowsEtwProcessRunner::new(*root_pid)
            .with_network(with_network)
            .with_file_io(with_file)
            .run()
            .await?;
        let deadline = Instant::now() + CAPTURE_TIMEOUT;
        let mut obs = SmokeObservations::default();

        while Instant::now() < deadline {
            let event = timeout(deadline - Instant::now(), stream.next()).await;
            let Some(event) = event.ok().flatten() else {
                break;
            };
            println!("{}", serde_json::to_string(&event)?);
            observe(&event, *root_pid, &mut obs);
            if obs.root_exit {
                record_grace_events(&mut stream, *root_pid, &mut obs).await?;
                break;
            }
        }

        drop(stream);
        if !(obs.root_present && obs.child_start && obs.child_exit && obs.root_exit) {
            return Err(format!(
                "missing lifecycle evidence: root_present={} child_start={} child_exit={} root_exit={}",
                obs.root_present, obs.child_start, obs.child_exit, obs.root_exit
            )
            .into());
        }
        if with_network && !obs.net_connect {
            return Err(format!(
                "missing network evidence: net_connect={} net_accept={} net_disconnect={} net_udp_send={}",
                obs.net_connect, obs.net_accept, obs.net_disconnect, obs.net_udp_send
            )
            .into());
        }
        if with_file
            && (!(obs.file_create
                && obs.file_write
                && obs.file_rename
                && obs.file_delete
                && obs.file_failure)
                || obs.readonly_probe_mutated)
        {
            return Err(format!(
                "invalid file evidence: file_create={} file_write={} file_rename={} file_delete={} file_failure={} readonly_probe_mutated={}",
                obs.file_create,
                obs.file_write,
                obs.file_rename,
                obs.file_delete,
                obs.file_failure,
                obs.readonly_probe_mutated
            )
            .into());
        }
        println!(
            "SMOKE PASS root_present={} child_start={} child_exit={} root_exit={} net_connect={} net_accept={} net_disconnect={} net_udp_send={} file_create={} file_write={} file_rename={} file_delete={} file_failure={} readonly_probe_mutated={}",
            obs.root_present,
            obs.child_start,
            obs.child_exit,
            obs.root_exit,
            obs.net_connect,
            obs.net_accept,
            obs.net_disconnect,
            obs.net_udp_send,
            obs.file_create,
            obs.file_write,
            obs.file_rename,
            obs.file_delete,
            obs.file_failure,
            obs.readonly_probe_mutated
        );
        Ok(())
    }

    async fn record_grace_events(
        stream: &mut agentsight_capture_core::EventStream,
        root_pid: u32,
        obs: &mut SmokeObservations,
    ) -> SmokeResult {
        let deadline = Instant::now() + ROOT_EXIT_GRACE;
        while Instant::now() < deadline {
            let Ok(Some(event)) = timeout(deadline - Instant::now(), stream.next()).await else {
                break;
            };
            println!("{}", serde_json::to_string(&event)?);
            observe(&event, root_pid, obs);
        }
        Ok(())
    }

    #[derive(Default)]
    struct SmokeObservations {
        root_present: bool,
        child_start: bool,
        child_exit: bool,
        root_exit: bool,
        net_connect: bool,
        net_accept: bool,
        net_disconnect: bool,
        net_udp_send: bool,
        file_create: bool,
        file_write: bool,
        file_rename: bool,
        file_delete: bool,
        file_failure: bool,
        readonly_probe_mutated: bool,
    }

    fn observe(event: &Event, root_pid: u32, obs: &mut SmokeObservations) {
        if event.source != "process" {
            return;
        }
        let event_name = event.data["event"].as_str();
        if let Some(path) = event.data["path"].as_str()
            && path.to_ascii_lowercase().ends_with("readonly_probe.txt")
            && event.data["mutation"].as_bool() == Some(true)
        {
            obs.readonly_probe_mutated = true;
        }
        if event.data["outcome"].as_str() == Some("failure")
            && event_name.is_some_and(|name| name.starts_with("FILE_"))
        {
            obs.file_failure = true;
        }
        match (event.pid == root_pid, event_name) {
            (true, Some("EXEC" | "PROCESS_PRESENT")) => obs.root_present = true,
            (true, Some("EXIT")) => obs.root_exit = true,
            (false, Some("EXEC")) => obs.child_start = true,
            (false, Some("EXIT")) => obs.child_exit = true,
            (_, Some("NET_CONNECT")) => obs.net_connect = true,
            (_, Some("NET_ACCEPT")) => obs.net_accept = true,
            (_, Some("NET_DISCONNECT")) => obs.net_disconnect = true,
            (_, Some("NET_UDP_SEND")) => obs.net_udp_send = true,
            (_, Some("FILE_CREATE")) => obs.file_create = true,
            (_, Some("FILE_WRITE")) => obs.file_write = true,
            (_, Some("FILE_RENAME")) => obs.file_rename = true,
            (_, Some("FILE_DELETE")) => obs.file_delete = true,
            _ => {}
        }
    }

    pub async fn target_root(with_network: bool, file_dir: Option<&Path>) -> SmokeResult {
        let current_exe = std::env::current_exe()?;
        sleep(START_DELAY).await;
        let mut cmd = Command::new(current_exe);
        cmd.arg("--target-child");
        if with_network {
            cmd.arg("--with-network");
        }
        if let Some(dir) = file_dir {
            cmd.arg("--with-file");
            cmd.arg("--file-dir");
            cmd.arg(dir);
        }
        let mut child: Child = cmd
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()?;
        println!("SMOKE target_child_pid={}", child.id());
        let status = child.wait()?;
        println!("SMOKE target_child_exit={status}");
        sleep(ROOT_EXIT_GRACE).await;
        Ok(())
    }

    pub async fn target_child(with_network: bool, file_dir: Option<&Path>) -> SmokeResult {
        println!(
            "SMOKE target_child_pid={} with_network={with_network} with_file={}",
            std::process::id(),
            file_dir.is_some()
        );
        if with_network {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let listener_addr = listener.local_addr()?;
            println!("SMOKE target_tcp_listener={listener_addr}");
            let accept_thread = std::thread::spawn(move || {
                let _ = listener.accept();
            });
            let stream = TcpStream::connect(listener_addr)?;
            println!("SMOKE target_tcp_client={}", stream.local_addr()?);
            drop(stream);
            let _ = accept_thread.join();

            let udp_sink = UdpSocket::bind("127.0.0.1:0")?;
            let udp_sender = UdpSocket::bind("127.0.0.1:0")?;
            let udp_target = udp_sink.local_addr()?;
            let _ = udp_sender.send_to(b"agentsight-etw-udp-smoke", udp_target)?;
            println!("SMOKE target_udp_sent={udp_target}");
        }
        if let Some(dir) = file_dir {
            run_file_ops(dir)?;
        }
        sleep(CHILD_LIFETIME).await;
        Ok(())
    }

    fn run_file_ops(dir: &Path) -> SmokeResult {
        let probe_path = dir.join("readonly_probe.txt");
        let probe_bytes = fs::read(&probe_path)?;
        println!(
            "SMOKE target_file_read={} bytes={}",
            probe_path.display(),
            probe_bytes.len()
        );

        let created_path = dir.join("created.txt");
        {
            let mut file = File::create(&created_path)?;
            file.write_all(b"agentsight-etw-file-smoke\n")?;
            file.flush()?;
        }
        println!("SMOKE target_file_created={}", created_path.display());

        // Intentional collision failure: create_new on an already existing file.
        let collision_err = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&created_path)
            .err()
            .map(|err| format!("{err:?}"));
        println!("SMOKE target_file_collision={collision_err:?}");

        // Intentional delete failure on a read-only file, then restore & clean up.
        let locked_path = dir.join("locked.txt");
        fs::write(&locked_path, b"locked")?;
        let mut perms = fs::metadata(&locked_path)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(&locked_path, perms)?;
        let delete_err = fs::remove_file(&locked_path)
            .err()
            .map(|err| format!("{err:?}"));
        println!("SMOKE target_file_delete_locked={delete_err:?}");
        let mut writable = fs::metadata(&locked_path)?.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        writable.set_readonly(false);
        fs::set_permissions(&locked_path, writable)?;
        fs::remove_file(&locked_path)?;

        let renamed_path = dir.join("renamed.txt");
        fs::rename(&created_path, &renamed_path)?;
        println!("SMOKE target_file_renamed={}", renamed_path.display());

        fs::remove_file(&renamed_path)?;
        println!("SMOKE target_file_deleted={}", renamed_path.display());
        Ok(())
    }
}

#[cfg(windows)]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut with_network = false;
    let mut with_file = false;
    let mut mode: Option<&str> = None;
    let mut file_dir: Option<std::path::PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--with-network" => with_network = true,
            "--with-file" => with_file = true,
            "--file-dir" => {
                let path = args.get(i + 1).ok_or("missing path after --file-dir")?;
                file_dir = Some(std::path::PathBuf::from(path));
                i += 1;
            }
            "--target-root" | "--target-child" if mode.is_none() => mode = Some(args[i].as_str()),
            other => return Err(format!("unknown smoke argument: {other}").into()),
        }
        i += 1;
    }
    match mode {
        Some("--target-root") => windows::target_root(with_network, file_dir.as_deref()).await,
        Some("--target-child") => windows::target_child(with_network, file_dir.as_deref()).await,
        None => windows::run(with_network, with_file).await,
        Some(other) => Err(format!("unknown smoke argument: {other}").into()),
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("windows_etw_smoke is Windows-only");
    std::process::exit(2);
}
