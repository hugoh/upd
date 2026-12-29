//! Runs the real binary against local listeners.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_upd");

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn config(target: u16, stats: u16, extra: &str) -> String {
    format!(
        r#"
        [checks]
        timeout = "1s"
        [checks.every]
        normal = "50ms"
        down = "50ms"
        [checks.list]
        ordered = ["tcp://127.0.0.1:{target}"]
        [stats]
        port = {stats}
        reports = ["10s"]
        {extra}
        "#
    )
}

fn spawn(config_path: &Path) -> Child {
    Command::new(BIN)
        .arg("-c")
        .arg(config_path)
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn signal(child: &Child, name: &str) {
    let status = Command::new("kill")
        .args([&format!("-{name}"), &child.id().to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

fn fetch(port: u16) -> Option<serde_json::Value> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream
        .write_all(b"GET /stats.json HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
        .ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    serde_json::from_str(reply.split_once("\r\n\r\n")?.1).ok()
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if let Some(found) = probe() {
            return found;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {what}");
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    wait_for("the process to exit", || child.try_wait().unwrap())
}

#[test]
fn prints_its_version() {
    for flag in ["-V", "--version"] {
        let output = Command::new(BIN).arg(flag).output().unwrap();

        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).starts_with("upd "));
    }
}

#[test]
fn a_missing_config_file_fails_with_a_message() {
    let output = Command::new(BIN)
        .args(["-c", "/nonexistent/upd.toml"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("/nonexistent/upd.toml"));
}

#[test]
fn an_invalid_config_names_the_key_at_fault() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    std::fs::write(
        &path,
        r#"
        [checks]
        timeout = "2s"
        [checks.every]
        normal = "0s"
        down = "1s"
        [checks.list]
        ordered = ["tcp://127.0.0.1:1"]
        "#,
    )
    .unwrap();

    let output = Command::new(BIN).arg("-c").arg(&path).output().unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("checks.every.normal"), "{stderr}");
    assert!(stderr.contains("must be greater than 0"), "{stderr}");
}

#[test]
fn without_a_config_file_it_says_where_it_looked() {
    let dir = tempfile::tempdir().unwrap();

    let output = Command::new(BIN)
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_CONFIG_DIRS")
        .env_remove("UPD_CONFIG")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("no configuration file found"), "{stderr}");
    assert!(stderr.contains("/etc/xdg/upd/upd.toml"), "{stderr}");
    assert!(stderr.contains("/etc/upd/upd.toml"), "{stderr}");
}

/// Runs upd in an empty directory with `vars` set, looking for the config in an XDG directory.
fn finds_the_config_through(vars: &[(&str, std::path::PathBuf)], config_dir: &Path) {
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let stats = free_port();
    std::fs::create_dir_all(config_dir.join("upd")).unwrap();
    std::fs::write(
        config_dir.join("upd/upd.toml"),
        config(target.local_addr().unwrap().port(), stats, ""),
    )
    .unwrap();
    let empty = tempfile::tempdir().unwrap();
    let mut command = Command::new(BIN);
    command
        .current_dir(empty.path())
        .env("HOME", empty.path())
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("XDG_CONFIG_DIRS")
        .env_remove("UPD_CONFIG")
        .stderr(Stdio::null());
    for (name, value) in vars {
        command.env(name, value);
    }
    let mut child = command.spawn().unwrap();

    wait_for("the stats", || {
        fetch(stats).filter(|json| json["isUp"] == true)
    });

    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
}

#[test]
fn the_config_is_found_in_xdg_config_home() {
    let dir = tempfile::tempdir().unwrap();

    finds_the_config_through(&[("XDG_CONFIG_HOME", dir.path().to_owned())], dir.path());
}

#[test]
fn the_config_is_found_in_xdg_config_dirs() {
    let dir = tempfile::tempdir().unwrap();

    finds_the_config_through(&[("XDG_CONFIG_DIRS", dir.path().to_owned())], dir.path());
}

#[test]
fn the_config_is_found_in_the_home_config_directory() {
    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join(".config");

    finds_the_config_through(&[("HOME", home.path().to_owned())], &config_dir);
}

#[test]
fn the_config_file_can_come_from_the_environment() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("elsewhere.toml");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let stats = free_port();
    std::fs::write(
        &path,
        config(target.local_addr().unwrap().port(), stats, ""),
    )
    .unwrap();
    let mut child = Command::new(BIN)
        .env("UPD_CONFIG", &path)
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    wait_for("the stats", || {
        fetch(stats).filter(|json| json["isUp"] == true)
    });

    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
}

#[test]
fn an_empty_config_variable_counts_as_unset() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".upd.toml"), "broken [").unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(BIN)
            .args(args)
            .current_dir(dir.path())
            .env("UPD_CONFIG", "")
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    let from_default = run(&[]);
    let from_empty_option = run(&["--config", ""]);

    assert!(
        from_default.contains("cannot configure app"),
        "{from_default}"
    );
    assert!(
        from_empty_option.contains("a value is required"),
        "{from_empty_option}"
    );
}

#[test]
fn environment_variables_are_expanded_in_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let stats = free_port();
    std::fs::write(
        &path,
        config(target.local_addr().unwrap().port(), stats, "")
            .replace("\"50ms\"", "\"${UPD_TEST_EVERY}\""),
    )
    .unwrap();
    let mut child = Command::new(BIN)
        .arg("-c")
        .arg(&path)
        .env("UPD_TEST_EVERY", "50ms")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    wait_for("the stats", || {
        fetch(stats).filter(|json| json["isUp"] == true)
    });

    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
}

#[test]
fn serves_stats_and_exits_cleanly_on_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let stats = free_port();
    std::fs::write(
        &path,
        config(target.local_addr().unwrap().port(), stats, ""),
    )
    .unwrap();
    let mut child = spawn(&path);

    let json = wait_for("the stats", || {
        fetch(stats).filter(|json| json["isUp"] == true)
    });

    assert_eq!(json["reports"][0]["period"], "10s");
    assert!(json["updVersion"].is_string());
    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
}

#[test]
fn sighup_reloads_the_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_port = target.local_addr().unwrap().port();
    let stats = free_port();
    std::fs::write(&path, config(target_port, stats, "")).unwrap();
    let mut child = spawn(&path);
    wait_for("the stats", || fetch(stats));

    std::fs::write(
        &path,
        config(target_port, stats, "").replace("[\"10s\"]", "[\"10s\", \"1h\"]"),
    )
    .unwrap();
    signal(&child, "HUP");

    wait_for("the new report period", || {
        fetch(stats).filter(|json| json["reports"].as_array().is_some_and(|r| r.len() == 2))
    });
    signal(&child, "INT");
    assert!(wait_for_exit(&mut child).success());
}

#[test]
fn runs_the_down_action_while_down_and_leaves_the_stop_command_for_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let (exec, stop) = (dir.path().join("exec"), dir.path().join("stop"));
    let closed = free_port();
    let stats = free_port();
    let down_action = format!(
        r#"
        [downAction]
        exec = "sh -c 'echo $UPD_ITERATION >> {}'"
        stopExec = "sh -c 'echo stopped >> {}'"
        [downAction.every]
        after = "10ms"
        repeat = "30ms"
        "#,
        exec.display(),
        stop.display()
    );
    std::fs::write(
        &path,
        format!("{down_action}\n{}", config(closed, stats, "")),
    )
    .unwrap();
    let mut child = spawn(&path);

    wait_for("repeated runs", || {
        let runs = std::fs::read_to_string(&exec).unwrap_or_default();
        (runs.lines().count() >= 2).then_some(())
    });
    let json = wait_for("a down report", || {
        fetch(stats).filter(|json| json["isUp"] == false)
    });
    assert!(json["downAction"]["iteration"].as_u64().is_some());

    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
    assert!(!stop.exists(), "the connection never came back");
}

/// Starts upd with its log in a file, so tests can read it.
fn spawn_logging(mut command: Command, config_path: &Path, log: &Path) -> Child {
    command
        .arg("-c")
        .arg(config_path)
        .stderr(std::fs::File::create(log).unwrap())
        .spawn()
        .unwrap()
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn process_runs(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn what_an_exited_command_left_behind_is_killed_and_its_failure_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let (pid_file, log) = (dir.path().join("pid"), dir.path().join("log"));
    let down_action = format!(
        r#"
        [downAction]
        exec = "sh -c 'sleep 60 & echo $! > {}; echo oops >&2; exit 3'"
        "#,
        pid_file.display()
    );
    std::fs::write(&path, config(free_port(), free_port(), &down_action)).unwrap();
    let mut child = spawn_logging(Command::new(BIN), &path, &log);

    let pid = wait_for("the background process", || {
        Some(read(&pid_file).trim().to_owned()).filter(|pid| !pid.is_empty())
    });
    wait_for("the failure to be logged", || {
        let log = read(&log);
        (log.contains("exit status: 3") && log.contains("oops")).then_some(())
    });
    assert!(process_runs(&pid), "it lives as long as the outage");

    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
    wait_for("the background process to die", || {
        (!process_runs(&pid)).then_some(())
    });
}

#[test]
fn the_stop_command_runs_on_recovery_even_when_a_reload_came_in_between() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let (exec, stop) = (dir.path().join("exec"), dir.path().join("stop"));
    let (target, stats) = (free_port(), free_port());
    let write = |after: &str| {
        let down_action = format!(
            r#"
            [downAction]
            exec = "sh -c 'echo run >> {}'"
            stopExec = "sh -c 'echo stop >> {}'"
            [downAction.every]
            after = "{after}"
            "#,
            exec.display(),
            stop.display()
        );
        std::fs::write(&path, config(target, stats, &down_action)).unwrap();
    };
    write("10ms");
    let log = dir.path().join("log");
    let mut child = spawn_logging(Command::new(BIN), &path, &log);
    wait_for("the command to run", || exec.exists().then_some(()));

    write("60s");
    signal(&child, "HUP");
    wait_for("the reload", || {
        (read(&log).matches("status changed up=false").count() == 2).then_some(())
    });
    assert!(!stop.exists(), "the connection has not come back yet");
    let _target = TcpListener::bind(("127.0.0.1", target)).unwrap();

    wait_for("the stop command", || stop.exists().then_some(()));
    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
    assert_eq!(read(&stop), "stop\n", "it runs once");
}

#[test]
fn a_slow_stop_command_does_not_hold_up_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let (exec, stopped) = (dir.path().join("exec"), dir.path().join("stopped"));
    let (target, stats) = (free_port(), free_port());
    let down_action = format!(
        r#"
        [downAction]
        exec = "touch {}"
        stopExec = "sh -c 'sleep 3; touch {}'"
        "#,
        exec.display(),
        stopped.display()
    );
    std::fs::write(&path, config(target, stats, &down_action)).unwrap();
    let mut child = spawn(&path);
    wait_for("the command to run", || exec.exists().then_some(()));
    let _target = TcpListener::bind(("127.0.0.1", target)).unwrap();
    wait_for("recovery", || {
        fetch(stats).filter(|json| json["isUp"] == true)
    });

    std::fs::write(
        &path,
        config(target, stats, &down_action).replace("[\"10s\"]", "[\"10s\", \"1h\"]"),
    )
    .unwrap();
    signal(&child, "HUP");
    wait_for("the new report period", || {
        fetch(stats).filter(|json| json["reports"].as_array().is_some_and(|r| r.len() == 2))
    });

    assert!(!stopped.exists(), "the reload waited for the stop command");
    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
    assert!(stopped.exists(), "shutdown lets the stop command finish");
}

/// Runs upd where no CA certificate can be found, checking `target`.
#[cfg(target_os = "linux")]
fn without_ca_certificates(dir: &Path) -> Command {
    let mut command = Command::new(BIN);
    command
        .env("SSL_CERT_FILE", dir.join("none.pem"))
        .env("SSL_CERT_DIR", dir.join("none"));
    command
}

#[cfg(target_os = "linux")]
#[test]
fn ca_certificates_are_only_needed_for_https_checks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let log = dir.path().join("log");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let stats = free_port();
    let settings = config(target.local_addr().unwrap().port(), stats, "");
    std::fs::write(&path, &settings).unwrap();
    let mut child = spawn_logging(without_ca_certificates(dir.path()), &path, &log);

    wait_for("the stats", || {
        assert!(child.try_wait().unwrap().is_none(), "{}", read(&log));
        fetch(stats).filter(|json| json["isUp"] == true)
    });
    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());

    std::fs::write(&path, settings.replace("tcp://", "https://")).unwrap();
    let mut child = spawn_logging(without_ca_certificates(dir.path()), &path, &log);
    assert_eq!(wait_for_exit(&mut child).code(), Some(1));
    assert!(read(&log).contains("CA certificates"), "{}", read(&log));
}

#[test]
fn a_crowd_of_stats_clients_does_not_make_the_connection_look_down() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let log = dir.path().join("log");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let stats = free_port();
    std::fs::write(
        &path,
        config(
            target.local_addr().unwrap().port(),
            stats,
            "readTimeout = \"60s\"",
        ),
    )
    .unwrap();
    std::thread::spawn(move || for _ in target.incoming() {});
    let mut command = Command::new("sh");
    command.args(["-c", "ulimit -n 128; exec \"$0\" \"$@\"", BIN]);
    let mut child = spawn_logging(command, &path, &log);
    wait_for("the stats", || {
        fetch(stats).filter(|json| json["isUp"] == true)
    });

    let crowd: Vec<_> = (0..200)
        .filter_map(|_| {
            let address = std::net::SocketAddr::from(([127, 0, 0, 1], stats));
            TcpStream::connect_timeout(&address, Duration::from_millis(200)).ok()
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));

    assert!(crowd.len() > 128);
    assert!(!read(&log).contains("up=false"), "a probe was starved");
    drop(crowd);
    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
}

#[test]
fn a_proxy_in_the_environment_does_not_answer_for_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upd.toml");
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut client in proxy.incoming().flatten() {
            let _ = client.read(&mut [0_u8; 1024]);
            let _ = client.write_all(
                b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            );
        }
    });
    let stats = free_port();
    std::fs::write(
        &path,
        config(free_port(), stats, "").replace("tcp://", "http://"),
    )
    .unwrap();
    let mut child = Command::new(BIN)
        .arg("-c")
        .arg(&path)
        .env("HTTP_PROXY", &proxy_url)
        .env("http_proxy", &proxy_url)
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let json = wait_for("the first check", || {
        fetch(stats).filter(|json| json["loop"]["totalChecksRun"].as_u64() >= Some(1))
    });

    signal(&child, "TERM");
    assert!(wait_for_exit(&mut child).success());
    assert_eq!(json["isUp"], false);
}
