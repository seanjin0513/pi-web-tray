use std::{
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream},
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};

use crate::process::{OwnedChild, Result};

pub const PORT: u16 = 30141;
const ADDR: SocketAddr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, PORT));
pub const URL: &str = "http://127.0.0.1:30141";

#[derive(Default)]
pub struct Service {
    child: Option<OwnedChild>,
    ready: bool,
    remote_password: Option<String>,
    remote_enabled: bool,
}

impl Service {
    pub fn load() -> Result<Self> {
        let password = read_password()?.filter(|password| valid_password(password));
        let remote_enabled = password.is_some() && enabled_path()?.is_file();
        Ok(Self {
            remote_password: password,
            remote_enabled,
            ..Self::default()
        })
    }

    pub fn allows_remote(&self) -> bool {
        self.remote_enabled
    }

    pub fn has_password(&self) -> bool {
        self.remote_password.is_some()
    }

    pub fn remote_password(&self) -> Option<&str> {
        self.remote_enabled
            .then(|| self.remote_password.as_deref())
            .flatten()
    }

    pub fn set_password(&mut self, password: String) -> Result<()> {
        if self.is_started() {
            return Err("请先停止服务再设置远程访问密码。".into());
        }
        if !valid_password(&password) {
            return Err("密码至少需要 8 个字符，且不能包含换行或控制字符。".into());
        }
        write_password(&password)?;
        self.remote_password = Some(password);
        Ok(())
    }

    pub fn enable_remote(&mut self) -> Result<()> {
        if self.is_started() {
            return Err("请先停止服务再开启远程访问。".into());
        }
        if !self.has_password() {
            return Err("请先设置远程访问密码。".into());
        }
        write_enabled(true)?;
        self.remote_enabled = true;
        Ok(())
    }

    pub fn disable_remote(&mut self) -> Result<()> {
        if self.is_started() {
            return Err("请先停止服务再关闭远程访问。".into());
        }
        write_enabled(false)?;
        self.remote_enabled = false;
        Ok(())
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn is_started(&self) -> bool {
        self.child.is_some()
    }

    pub fn start(&mut self, command: Command) -> Result<()> {
        self.start_at(command, ADDR, Duration::from_secs(30))
    }

    fn start_at(
        &mut self,
        mut command: Command,
        addr: SocketAddr,
        timeout: Duration,
    ) -> Result<()> {
        if self.is_started() {
            return Err("已有本应用启动的 Pi Web 进程，请先停止。".into());
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            return Err(format!("{addr} 已被占用。不会接管或停止其他服务。"));
        }
        command.args([
            "--no-open",
            "--hostname",
            self.hostname(),
            "--port",
            &addr.port().to_string(),
        ]);
        command.env("PI_WEB_HOSTNAME", self.hostname());
        if self.allows_remote() {
            command.env("PI_WEB_PASSWORD", self.remote_password.as_deref().unwrap());
        } else {
            command.env_remove("PI_WEB_PASSWORD");
        }
        self.child = Some(OwnedChild::spawn(command).map_err(|e| format!("无法启动 Pi Web：{e}"))?);
        let deadline = Instant::now() + timeout;
        let error = loop {
            if let Err(error) = self.poll() {
                break error;
            }
            let child = self.child.as_ref().unwrap();
            // A listener on this port alone is not evidence our server started.
            if ready_line(&child.stdout()) && http_ready(addr) {
                let protected = !self.allows_remote()
                    || match http_status(addr, "/api/sessions") {
                        Some(401) => true,
                        None => false,
                        _ => break "未能确认 Pi Web 的密码保护，已取消远程访问启动。".into(),
                    };
                if protected {
                    self.ready = true;
                    return Ok(());
                }
            }
            if Instant::now() >= deadline {
                break format!("Pi Web 启动超时。\n{}", child.detail());
            }
            thread::sleep(Duration::from_millis(150));
        };
        if let Err(stop_error) = self.stop() {
            return Err(format!("{error}\n{stop_error}"));
        }
        Err(error)
    }

    fn hostname(&self) -> &'static str {
        if self.allows_remote() {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        }
    }

    pub fn stop(&mut self) -> Result<()> {
        self.ready = false;
        if let Some(child) = self.child.as_mut() {
            child.stop().map_err(|e| format!("停止 Pi Web 失败：{e}"))?;
        }
        self.child = None;
        Ok(())
    }

    pub fn poll(&mut self) -> Result<()> {
        if let Some(child) = self.child.as_mut()
            && let Some(status) = child
                .try_wait()
                .map_err(|e| format!("检查 Pi Web 进程失败：{e}"))?
        {
            let message = format!("Pi Web 已退出（{status}）。\n{}", child.detail());
            self.child = None;
            self.ready = false;
            return Err(message);
        }
        Ok(())
    }
}

fn ready_line(stdout: &str) -> bool {
    stdout.lines().any(|line| {
        let line = line.trim();
        line.starts_with("✓ Ready in ") || line.starts_with("Ready in ")
    })
}

fn password_path() -> Result<PathBuf> {
    dirs::data_dir()
        .map(|dir| dir.join("Pi Web Tray").join("remote-access-password"))
        .ok_or("找不到应用数据目录。".into())
}

fn enabled_path() -> Result<PathBuf> {
    Ok(password_path()?.with_file_name("remote-access-enabled"))
}

fn valid_password(password: &str) -> bool {
    password.chars().count() >= 8 && !password.chars().any(char::is_control)
}

fn read_password() -> Result<Option<String>> {
    match fs::read_to_string(password_path()?) {
        Ok(password) if valid_password(&password) => Ok(Some(password)),
        Ok(_) => Err("已保存的远程访问密码无效，请重新设置。".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("读取远程访问密码失败：{error}")),
    }
}

fn write_password(password: &str) -> Result<()> {
    let path = password_path()?;
    fs::create_dir_all(path.parent().unwrap()).map_err(|e| format!("创建应用数据目录失败：{e}"))?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let permissions = fs::Permissions::from_mode(0o600);
        // Keep an existing password file private too.
        let mut file = options
            .open(&path)
            .map_err(|e| format!("保存远程访问密码失败：{e}"))?;
        file.set_permissions(permissions)
            .map_err(|e| format!("保存远程访问密码失败：{e}"))?;
        file.write_all(password.as_bytes())
            .map_err(|e| format!("保存远程访问密码失败：{e}"))
    }
    #[cfg(not(unix))]
    {
        let mut file = options
            .open(&path)
            .map_err(|e| format!("保存远程访问密码失败：{e}"))?;
        file.write_all(password.as_bytes())
            .map_err(|e| format!("保存远程访问密码失败：{e}"))
    }
}

fn write_enabled(enabled: bool) -> Result<()> {
    let path = enabled_path()?;
    if enabled {
        fs::create_dir_all(path.parent().unwrap())
            .map_err(|e| format!("创建应用数据目录失败：{e}"))?;
        fs::write(path, b"1").map_err(|e| format!("保存远程访问开关失败：{e}"))
    } else {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("关闭远程访问失败：{error}")),
        }
    }
}

fn http_ready(addr: SocketAddr) -> bool {
    http_status(addr, "/").is_some_and(|status| (200..500).contains(&status))
}

fn http_status(addr: SocketAddr, path: &str) -> Option<u16> {
    let timeout = Duration::from_millis(500);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.set_read_timeout(Some(timeout)).ok()?;
    stream.set_write_timeout(Some(timeout)).ok()?;
    stream.write_all(request.as_bytes()).ok()?;
    let mut first = [0; 12];
    stream.read_exact(&mut first).ok()?;
    if !first.starts_with(b"HTTP/1.") || first[8] != b' ' {
        return None;
    }
    std::str::from_utf8(&first[9..12]).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    const PASSWORD: &str = "test-password-1234567890_";

    fn free_addr() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    }

    fn server_command(remote: bool, auth_status: u16) -> Command {
        let mut command = Command::new("node");
        command.args([
            "-e",
            r#"
const assert = require('node:assert/strict');
const args = process.argv.slice(1);
const hostname = args[args.indexOf('--hostname') + 1];
assert.equal(hostname, process.env.TEST_HOSTNAME);
assert.equal(process.env.PI_WEB_HOSTNAME, hostname);
assert.ok(args.includes('--no-open'));
if (hostname === '0.0.0.0') assert.equal(process.env.PI_WEB_PASSWORD, process.env.TEST_PASSWORD);
else assert.equal(process.env.PI_WEB_PASSWORD, undefined);
require('node:http').createServer((request, response) => {
    response.writeHead(request.url === '/api/sessions' ? Number(process.env.TEST_AUTH_STATUS) : 200);
    response.end();
}).listen(Number(args[args.indexOf('--port') + 1]), '127.0.0.1', () => console.log('Ready in 1ms'));
"#,
            "--",
        ]);
        // The fixture verifies the public bind argument but only opens a loopback test socket.
        command.env(
            "TEST_HOSTNAME",
            if remote { "0.0.0.0" } else { "127.0.0.1" },
        );
        command.env("TEST_PASSWORD", PASSWORD);
        command.env("TEST_AUTH_STATUS", auth_status.to_string());
        command.env("PI_WEB_HOSTNAME", "0.0.0.0");
        command
    }

    fn remote_service() -> Service {
        Service {
            remote_password: Some(PASSWORD.into()),
            remote_enabled: true,
            ..Service::default()
        }
    }

    #[test]
    fn remote_access_defaults_off_and_rejects_invalid_passwords() {
        let service = Service::default();
        assert!(!service.allows_remote());
        assert_eq!(service.hostname(), "127.0.0.1");
        assert!(!valid_password(""));
        assert!(!valid_password("short"));
        assert!(!valid_password("password\n"));
        assert!(valid_password(PASSWORD));
        let service = remote_service();
        assert_eq!(service.hostname(), "0.0.0.0");
    }

    #[test]
    fn remote_password_survives_stop_and_restart_until_disabled() {
        let mut service = remote_service();
        for _ in 0..2 {
            service
                .start_at(
                    server_command(true, 401),
                    free_addr(),
                    Duration::from_secs(10),
                )
                .unwrap();
            assert!(service.is_ready());
            assert!(service.disable_remote().is_err());
            assert_eq!(service.remote_password(), Some(PASSWORD));
            service.stop().unwrap();
            assert!(!service.is_started());
            assert_eq!(service.remote_password(), Some(PASSWORD));
        }
        service.remote_enabled = false;
        service
            .start_at(
                server_command(false, 200),
                free_addr(),
                Duration::from_secs(10),
            )
            .unwrap();
        assert!(service.is_ready());
        assert!(!service.allows_remote());
        service.stop().unwrap();
    }

    #[test]
    fn stops_remote_server_if_password_protection_is_missing() {
        for status in [200, 403, 404] {
            let mut service = remote_service();
            let addr = free_addr();
            let error = service
                .start_at(server_command(true, status), addr, Duration::from_secs(10))
                .unwrap_err();
            assert!(error.contains("密码保护"), "{error}");
            assert!(!service.is_ready());
            assert!(!service.is_started());
            assert!(TcpStream::connect(addr).is_err());
        }
    }

    #[test]
    fn never_takes_over_an_occupied_port() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let error = Service::default()
            .start_at(Command::new("should-not-start"), addr, Duration::ZERO)
            .unwrap_err();
        assert!(error.contains("已被占用"));
        assert!(TcpStream::connect(addr).is_ok());
    }

    #[test]
    fn requires_next_ready_line_and_accepts_http_auth() {
        assert!(ready_line("▲ Next.js\n✓ Ready in 187ms"));
        assert!(!ready_line("Not Ready in 187ms"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let responder = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
        });
        assert!(http_ready(addr));
        responder.join().unwrap();
    }
}
