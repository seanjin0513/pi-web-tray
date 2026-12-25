use std::{
    sync::mpsc::{self, RecvTimeoutError, Sender},
    thread,
    time::Duration,
};

use inputbox::{InputBox, InputMode};
use semver::Version;
use tauri::{
    AppHandle, Manager, RunEvent, Wry,
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::TrayIconBuilder,
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

use crate::{
    process::Result,
    runtime::{Installed, Package, Runtime},
    service::{PORT, Service, URL},
};

#[derive(Clone, Copy)]
enum Action {
    Start,
    Open,
    Restart,
    Stop,
    ToggleRemote,
    SetRemotePassword,
    RemoteInfo,
    Check(Package),
    Quit,
}

impl Action {
    fn from_menu(id: &str) -> Option<Self> {
        Some(match id {
            "start" => Self::Start,
            "open" => Self::Open,
            "restart" => Self::Restart,
            "stop" => Self::Stop,
            "remote" => Self::ToggleRemote,
            "set-password" => Self::SetRemotePassword,
            "remote-info" => Self::RemoteInfo,
            "check-pi" => Self::Check(Package::Pi),
            "check-web" => Self::Check(Package::Web),
            "quit" => Self::Quit,
            _ => return None,
        })
    }
}

#[derive(Clone)]
struct Items {
    status: MenuItem<Wry>,
    open: MenuItem<Wry>,
    start: MenuItem<Wry>,
    restart: MenuItem<Wry>,
    stop: MenuItem<Wry>,
    remote: CheckMenuItem<Wry>,
    set_password: MenuItem<Wry>,
    remote_info: MenuItem<Wry>,
    pi: MenuItem<Wry>,
    web: MenuItem<Wry>,
    quit: MenuItem<Wry>,
}

impl Items {
    fn show(&self, text: &str, busy: bool, service: &Service) {
        let _ = self.status.set_text(format!("Pi Web：{text}"));
        let _ = self.open.set_enabled(!busy && service.is_ready());
        let _ = self.start.set_enabled(!busy && !service.is_started());
        let _ = self.restart.set_enabled(!busy && service.is_started());
        let _ = self.stop.set_enabled(!busy && service.is_started());
        let _ = self.remote.set_checked(service.allows_remote());
        let _ = self.remote.set_enabled(!busy);
        let _ = self.set_password.set_enabled(!busy);
        let _ = self
            .remote_info
            .set_enabled(!busy && service.allows_remote());
        let _ = self.pi.set_enabled(!busy);
        let _ = self.web.set_enabled(!busy);
        let _ = self.quit.set_enabled(!busy);
    }
}

pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|_, _, _| {}))
        .plugin(tauri_plugin_dialog::init());
    #[cfg(target_os = "macos")]
    let builder = builder.enable_macos_default_menu(false);

    let app = builder
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let (tx, rx) = mpsc::channel::<Action>();
            app.manage(tx.clone());
            let item = |id, text, enabled| MenuItem::with_id(app, id, text, enabled, None::<&str>);
            let items = Items {
                status: item("status", "Pi Web：启动中…", false)?,
                open: item("open", "在浏览器中打开", false)?,
                start: item("start", "启动服务", false)?,
                restart: item("restart", "重启服务", false)?,
                stop: item("stop", "停止服务", false)?,
                remote: CheckMenuItem::with_id(
                    app,
                    "remote",
                    "允许其他设备访问",
                    false,
                    false,
                    None::<&str>,
                )?,
                set_password: item("set-password", "设置远程访问密码…", false)?,
                remote_info: item("remote-info", "查看远程访问信息…", false)?,
                pi: item("check-pi", "检查并更新 Pi CLI…", false)?,
                web: item("check-web", "检查并更新 Pi Web…", false)?,
                quit: item("quit", "退出 Pi Web Tray", false)?,
            };
            let service_separator = PredefinedMenuItem::separator(app)?;
            let update_separator = PredefinedMenuItem::separator(app)?;
            let menu = Menu::with_items(
                app,
                &[
                    &items.status,
                    &items.open,
                    &items.start,
                    &items.restart,
                    &items.stop,
                    &items.remote,
                    &items.set_password,
                    &items.remote_info,
                    &service_separator,
                    &items.pi,
                    &items.web,
                    &update_separator,
                    &items.quit,
                ],
            )?;
            let builder = TrayIconBuilder::with_id("pi-web-tray")
                .menu(&menu)
                .tooltip("Pi Web Tray")
                .show_menu_on_left_click(true)
                .on_menu_event(move |_, event| {
                    if let Some(action) = Action::from_menu(event.id().as_ref()) {
                        let _ = tx.send(action);
                    }
                });
            let builder = builder.icon(
                app.default_window_icon()
                    .expect("packaged application icon")
                    .clone(),
            );
            builder.build(app)?;

            let app = app.handle().clone();
            let update_app = app.clone();
            thread::spawn(move || {
                if let Ok(runtime) = Runtime::find()
                    && let Some(notice) = startup_update_notice(|package| runtime.versions(package))
                {
                    alert(&update_app, "发现更新", notice, MessageDialogKind::Info);
                }
            });
            thread::spawn(move || {
                let mut service = match Service::load() {
                    Ok(service) => service,
                    Err(error) => {
                        alert(&app, "远程访问设置", error, MessageDialogKind::Error);
                        Service::default()
                    }
                };
                dispatch(&app, &items, &mut service, Action::Start);
                loop {
                    match rx.recv_timeout(Duration::from_secs(1)) {
                        Ok(action) => {
                            if dispatch(&app, &items, &mut service, action) {
                                break;
                            }
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            if let Err(error) = service.poll() {
                                items.show("服务异常", false, &service);
                                alert(&app, "Pi Web 服务异常", error, MessageDialogKind::Error);
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            });
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("启动 Pi Web Tray 失败");

    app.run(|app, event| {
        if let RunEvent::ExitRequested {
            code: None, api, ..
        } = event
        {
            api.prevent_exit();
            let _ = app.state::<Sender<Action>>().send(Action::Quit);
        }
    });
}

fn start(service: &mut Service) -> Result<()> {
    let runtime = Runtime::find()?;
    let web = runtime.installed(Package::Web)?;
    if service.allows_remote() {
        web.require_remote_support()?;
    }
    service.start(runtime.command(&web))
}

fn dispatch(app: &AppHandle, items: &Items, service: &mut Service, action: Action) -> bool {
    let phase = match action {
        Action::Start => "启动中…",
        Action::Open => "打开浏览器…",
        Action::Restart => "重启中…",
        Action::Stop | Action::Quit => "停止中…",
        Action::ToggleRemote => "切换远程访问…",
        Action::SetRemotePassword => "设置密码…",
        Action::RemoteInfo => "读取远程访问信息…",
        Action::Check(_) => "检查更新中…",
    };
    items.show(phase, true, service);
    let result = match action {
        Action::Start => start(service),
        Action::Open => service.poll().and_then(|_| {
            if !service.is_ready() {
                return Err("服务还没有启动。".into());
            }
            open::that(URL).map_err(|e| format!("无法打开默认浏览器：{e}"))
        }),
        Action::Restart => service.stop().and_then(|_| start(service)),
        Action::Stop | Action::Quit => service.stop(),
        Action::ToggleRemote => toggle_remote(app, service),
        Action::SetRemotePassword => set_remote_password(app, service),
        Action::RemoteInfo => {
            remote_info(app, service);
            Ok(())
        }
        Action::Check(package) => check(app, items, service, package),
    };
    let status = if service.is_ready() && service.allows_remote() {
        "运行中 · 允许其他设备访问 · :30141"
    } else if service.is_ready() {
        "运行中 · 127.0.0.1:30141"
    } else if result.is_err() {
        "操作失败"
    } else {
        "已停止"
    };
    items.show(status, false, service);
    match result {
        Ok(()) if matches!(action, Action::Quit) => {
            app.exit(0);
            return true;
        }
        Err(error) => alert(app, "Pi Web Tray", error, MessageDialogKind::Error),
        Ok(()) => {}
    }
    false
}

fn toggle_remote(app: &AppHandle, service: &mut Service) -> Result<()> {
    if service.allows_remote() {
        let restart = service.is_started();
        if restart {
            service.stop()?;
        }
        service.disable_remote()?;
        if restart {
            start(service)?;
        }
        return Ok(());
    }

    if !service.has_password() {
        let Some(password) = ask_password()? else {
            return Ok(());
        };
        service.set_password(password)?;
    }
    if !app
        .dialog()
        .message("开启后，同一网络中能连接本机的设备可以凭密码使用 Pi Web，并通过代理执行本机命令。\n\n连接使用 HTTP，内容和密码未经加密。请仅在可信网络或 VPN 中启用，不要直接暴露到互联网。\n\n运行中的服务会重启，当前任务会中断。是否开启？")
        .title("允许其他设备访问")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom("开启".into(), "取消".into()))
        .blocking_show()
    {
        return Ok(());
    }

    let runtime = Runtime::find()?;
    runtime.installed(Package::Web)?.require_remote_support()?;
    let restart = service.is_started();
    if restart {
        service.stop()?;
    }
    service.enable_remote()?;
    if restart && let Err(error) = start(service) {
        service.disable_remote()?;
        return match start(service) {
            Ok(()) => Err(format!("远程访问开启失败，已恢复仅本机访问。\n{error}")),
            Err(restore) => Err(format!(
                "远程访问开启失败，本机服务也未能恢复。\n{error}\n\n{restore}"
            )),
        };
    }
    remote_info(app, service);
    Ok(())
}

fn set_remote_password(app: &AppHandle, service: &mut Service) -> Result<()> {
    let Some(password) = ask_password()? else {
        return Ok(());
    };
    let was_remote = service.allows_remote();
    let restart = service.is_started();
    if restart {
        service.stop()?;
    }
    service.set_password(password)?;
    if restart && let Err(error) = start(service) {
        if was_remote {
            service.disable_remote()?;
        }
        return match start(service) {
            Ok(()) => Err(format!("密码已保存，但服务未能按原状态启动。\n{error}")),
            Err(restore) => Err(format!(
                "密码已保存，服务也未能恢复。\n{error}\n\n{restore}"
            )),
        };
    }
    if was_remote {
        remote_info(app, service);
    } else {
        alert(
            app,
            "远程访问密码",
            "密码已保存。开启「允许其他设备访问」后即可使用。".into(),
            MessageDialogKind::Info,
        );
    }
    Ok(())
}

fn ask_password() -> Result<Option<String>> {
    let Some(password) = InputBox::new()
        .title("设置远程访问密码")
        .prompt("请输入至少 8 个字符的密码。")
        .mode(InputMode::Password)
        .ok_label("下一步")
        .cancel_label("取消")
        .show()
        .map_err(|error| format!("无法打开密码输入框：{error}"))?
    else {
        return Ok(None);
    };
    if password.chars().count() < 8 || password.chars().any(char::is_control) {
        return Err("密码至少需要 8 个字符，且不能包含换行或控制字符。".into());
    }
    let Some(confirmation) = InputBox::new()
        .title("确认远程访问密码")
        .prompt("请再次输入相同密码。")
        .mode(InputMode::Password)
        .ok_label("保存")
        .cancel_label("取消")
        .show()
        .map_err(|error| format!("无法打开密码输入框：{error}"))?
    else {
        return Ok(None);
    };
    if password != confirmation {
        return Err("两次输入的密码不一致。".into());
    }
    Ok(Some(password))
}

fn remote_info(app: &AppHandle, service: &Service) {
    let Some(password) = service.remote_password() else {
        return;
    };
    let addresses = Runtime::find().and_then(|runtime| runtime.remote_addresses());
    let addresses = match addresses {
        Ok(addresses) if !addresses.is_empty() => addresses
            .iter()
            .map(|address| format!("http://{address}:{PORT}"))
            .collect::<Vec<_>>()
            .join("\n"),
        Ok(_) => "暂未发现可供其他设备访问的 IPv4 地址，请检查网络连接。".into(),
        Err(error) => format!("无法读取访问地址：{error}"),
    };
    let state = if service.is_ready() {
        "在其他设备的浏览器中打开以上地址，使用下方密码登录。"
    } else {
        "服务当前未运行，请先从托盘启动服务。"
    };
    alert(
        app,
        "远程访问信息",
        format!(
            "{addresses}\n\n{state}\n\n访问密码：\n{password}\n\n密码保存在本机应用数据目录中。关闭远程访问后仍会保留，重新开启时继续使用。\nHTTP 未加密，请仅在可信网络或 VPN 中使用。"
        ),
        MessageDialogKind::Info,
    );
}

fn startup_update_notice(
    versions: impl Fn(Package) -> Result<(Installed, Version)>,
) -> Option<String> {
    let updates: Vec<_> = [Package::Pi, Package::Web]
        .into_iter()
        .filter_map(|package| {
            let (installed, latest) = versions(package).ok()?;
            latest
                .cmp_precedence(&installed.version)
                .is_gt()
                .then(|| format!("{}：{} → {latest}", package.label(), installed.version))
        })
        .collect();
    (!updates.is_empty()).then(|| {
        format!(
            "{}\n\n如需安装，请在托盘菜单中选择对应的「检查并更新」。",
            updates.join("\n")
        )
    })
}

fn check(app: &AppHandle, items: &Items, service: &mut Service, package: Package) -> Result<()> {
    let runtime = Runtime::find()?;
    let (previous, latest) = runtime.versions(package)?;
    let label = package.label();
    let internal = previous
        .internal_pi
        .as_ref()
        .filter(|_| package == Package::Web)
        .map(|v| format!("\n当前网页使用的 Pi 依赖：{v}"))
        .unwrap_or_default();
    let versions = format!(
        "当前版本：{}\nnpm 稳定版：{latest}{internal}",
        previous.version
    );
    if !latest.cmp_precedence(&previous.version).is_gt() {
        alert(app, label, versions, MessageDialogKind::Info);
        return Ok(());
    }
    let restart = package == Package::Web && service.is_started();
    let note = match package {
        Package::Web if restart => {
            "服务将暂停后重启，运行中的任务可能中断。网页使用的 Pi 随 Pi Web 更新。"
        }
        Package::Web => "网页使用的 Pi 随 Pi Web 更新。已停止的服务不会自动启动。",
        Package::Pi => "仅更新全局 Pi CLI，不会更新或重启 Pi Web。",
    };
    if !app
        .dialog()
        .message(format!("{versions}\n\n{note}\n\n现在更新 {label}？"))
        .title("确认更新")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "更新".into(),
            "取消".into(),
        ))
        .blocking_show()
    {
        return Ok(());
    }
    items.show("更新中…", true, service);
    if restart {
        service.stop()?;
    }
    let install = (|| {
        if package == Package::Web {
            runtime.ensure_web_stopped(&previous)?;
        }
        runtime.install(package, &latest)
    })();
    let restore = if restart {
        items.show("重新启动服务…", true, service);
        start(service)
    } else {
        Ok(())
    };
    match (install, restore) {
        (Ok(updated), Ok(())) => {
            let internal = updated
                .internal_pi
                .filter(|_| package == Package::Web)
                .map(|v| format!("\n网页使用的 Pi 依赖：{v}"))
                .unwrap_or_default();
            alert(
                app,
                "更新完成",
                format!("{label} 已更新到 {}。{internal}", updated.version),
                MessageDialogKind::Info,
            );
            Ok(())
        }
        (Ok(updated), Err(error)) => Err(format!(
            "{label} 已更新到 {}，但服务未能重启。\n{error}",
            updated.version
        )),
        (Err(error), Ok(())) if restart => {
            Err(format!("更新未完成，但 Pi Web 服务已恢复。\n{error}"))
        }
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(restart)) => Err(format!(
            "更新未完成，服务也未能恢复。\n{error}\n\n{restart}"
        )),
    }
}

fn alert(app: &AppHandle, title: &str, message: String, kind: MessageDialogKind) {
    app.dialog()
        .message(message)
        .title(title)
        .kind(kind)
        .show(|_| {});
}

#[cfg(test)]
mod tests {
    use super::*;

    fn versions(current: &str, latest: &str) -> Result<(Installed, Version)> {
        Ok((
            Installed {
                entry: Default::default(),
                version: Version::parse(current).unwrap(),
                internal_pi: None,
            },
            Version::parse(latest).unwrap(),
        ))
    }

    #[test]
    fn startup_notice_only_lists_available_updates() {
        let notice = startup_update_notice(|package| match package {
            Package::Pi => Err("not installed".into()),
            Package::Web => versions("0.9.0", "0.18.0"),
        });
        let notice = notice.unwrap();
        assert!(notice.contains("Pi Web：0.9.0 → 0.18.0"));
        assert!(!notice.contains("Pi CLI"));

        let notice = startup_update_notice(|_| versions("1.0.0", "1.1.0")).unwrap();
        assert!(notice.contains("Pi CLI：1.0.0 → 1.1.0\nPi Web：1.0.0 → 1.1.0"));

        let notice = startup_update_notice(|package| match package {
            Package::Pi => versions("1.0.0", "1.0.0+build"),
            Package::Web => versions("2.0.0", "1.0.0"),
        });
        assert!(notice.is_none());
        assert!(startup_update_notice(|_| Err("offline".into())).is_none());
    }
}
