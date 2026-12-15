use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use glib::translate::FromGlibPtrNone;
use gtk::gdk::prelude::*;
use gtk::prelude::*;
use adw::prelude::*;
use gtk::{
    Align, Box, Button, Image, Label, Orientation,
    ScrolledWindow, Separator, Spinner, TextView,
};

use crate::apt_worker::run_apt_op;
use crate::i18n;

/// 主窗口指针(后台线程请求密码时在主线程重建窗口用)
static MAIN_WINDOW: AtomicUsize = AtomicUsize::new(0);

/// 记录主窗口(应用启动时调用一次)
pub fn set_main_window(w: &adw::ApplicationWindow) {
    MAIN_WINDOW.store(w.as_ptr() as usize, Ordering::Relaxed);
}

/// 取主窗口(借用,不增加引用计数;应用存活期间有效)
pub(crate) fn main_window() -> Option<adw::ApplicationWindow> {
    let ptr = MAIN_WINDOW.load(Ordering::Relaxed) as *mut adw::ffi::AdwApplicationWindow;
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { adw::ApplicationWindow::from_glib_none(ptr) })
}

/// 应用图标名(打包时安装到 hicolor)
const APP_ICON_NAME: &str = "com.liangzhaoyuan12.aptmanager";

/// .deb 安装包控制信息
struct DebInfo {
    package: String,
    version: String,
    architecture: String,
    maintainer: String,
    installed_size: u64, // KB
    depends: String,
    homepage: String,
    description: String,
    file_size: u64,
}

/// 读取 .deb 控制信息(走 dpkg-deb -f,无需额外压缩库)
fn read_deb_info(path: &str) -> Option<DebInfo> {
    use std::collections::BTreeMap;

    let out = std::process::Command::new("dpkg-deb")
        .arg("-f")
        .arg(path)
        .args([
            "Package",
            "Version",
            "Architecture",
            "Maintainer",
            "Installed-Size",
            "Depends",
            "Homepage",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }

    // 解析输出为 map: 每行 "FieldName: value"，支持多行值(缩进续行)
    let text = String::from_utf8_lossy(&out.stdout);
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut current_key: Option<String> = None;
    let mut current_val = String::new();

    for line in text.lines() {
        if line.starts_with(char::is_uppercase) || line.starts_with(char::is_alphabetic) {
            // 新字段: 写入上一个
            if let Some(key) = current_key.take() {
                fields.insert(key, current_val.trim().to_string());
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_string();
                let val = v.trim().to_string();
                current_key = Some(key);
                current_val = val;
            }
        } else if line.starts_with(' ') || line.starts_with('\t') {
            // 续行
            current_val.push('\n');
            current_val.push_str(line.trim());
        }
    }
    if let Some(key) = current_key.take() {
        fields.insert(key, current_val.trim().to_string());
    }

    // Description 多行,单独取
    let desc_out = std::process::Command::new("dpkg-deb")
        .arg("-f")
        .arg(path)
        .arg("Description")
        .output()
        .ok()?;
    let description = String::from_utf8_lossy(&desc_out.stdout).trim().to_string();
    let file_size = std::fs::metadata(path).ok()?.len();

    let get = |key: &str| -> String {
        fields.get(key).cloned().unwrap_or_default()
    };

    Some(DebInfo {
        package: get("Package"),
        version: get("Version"),
        architecture: get("Architecture"),
        maintainer: get("Maintainer"),
        installed_size: get("Installed-Size").parse().unwrap_or(0),
        depends: get("Depends"),
        homepage: get("Homepage"),
        description,
        file_size,
    })
}

/// .deb 包相对系统已安装版本的动作
#[derive(Debug)]
enum DebAction {
    /// 未安装,或版本相同(重装)
    Install,
    /// 待装版本更高 → 按钮显示「更新」
    Upgrade,
    /// 待装版本更低 → 禁止安装,携带系统已安装版本
    Downgrade(String),
}

/// 判定 .deb 的安装动作(纯函数,便于测试)。
/// 用 dpkg 版本比较规则,避免 "1.0~rc1" 这类字符串被字典序误判。
fn deb_action(deb_version: &str, installed: Option<&str>) -> DebAction {
    use std::cmp::Ordering;
    match installed {
        None => DebAction::Install,
        Some(iv) => match crate::apt_index::vercmp(deb_version, iv) {
            Ordering::Greater => DebAction::Upgrade,
            Ordering::Less => DebAction::Downgrade(iv.to_string()),
            Ordering::Equal => DebAction::Install,
        },
    }
}

/// .deb 包安装详情对话框:显示控制信息 + 安装/更新按钮。
/// 已安装同名包时按版本关系决定:更高显示「更新」,更低则禁用安装并提示。
/// on_installed 在安装完成后回调(主窗口刷新用)。
pub fn show_deb_dialog(path: &str, on_installed: impl Fn() + 'static) {
    let win = main_window(); // 可能为空(纯 deb 打开时无主窗口)
    let Some(info) = read_deb_info(path) else {
        eprintln!("无法读取 deb 包信息: {path}");
        show_deb_error(win.as_ref(), path);
        return;
    };

    // 查询系统已安装版本(按 deb 架构匹配),据此决定按钮文案与可用性
    let installed = crate::apt_index::installed_version_of(&info.package, &info.architecture);
    let action = deb_action(&info.version, installed.as_deref());

    let dialog = adw::Dialog::new();
    dialog.set_title(i18n::t("deb_install"));
    dialog.set_content_width(480);
    dialog.set_content_height(400);
    dialog.add_css_class("about-dialog");

    let root_content = Box::new(Orientation::Vertical, 8);
    root_content.set_margin_top(16);
    root_content.set_margin_bottom(12);
    root_content.set_margin_start(20);
    root_content.set_margin_end(20);

    // ---- 顶栏:图标 + 包名/版本(左),安装按钮(右上)----
    let top = Box::new(Orientation::Horizontal, 10);

    let icon = Image::from_icon_name("package-x-generic");
    icon.set_pixel_size(40);
    icon.set_valign(Align::Center);
    top.append(&icon);

    let title_box = Box::new(Orientation::Vertical, 0);
    title_box.set_valign(Align::Center);
    let name = Label::new(Some(&info.package));
    name.add_css_class("about-app-name");
    name.set_xalign(0.0);
    title_box.append(&name);
    let ver = Label::new(Some(&info.version));
    ver.add_css_class("about-version");
    ver.set_xalign(0.0);
    title_box.append(&ver);
    top.append(&title_box);

    let spacer = Box::new(Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    top.append(&spacer);

    let (btn_label, blocked) = match &action {
        DebAction::Upgrade => (i18n::t("update"), false),
        DebAction::Downgrade(_) => (i18n::t("install"), true),
        DebAction::Install => (i18n::t("install"), false),
    };
    let install = Button::with_label(btn_label);
    install.add_css_class("suggested-action");
    install.set_sensitive(!blocked);
    top.append(&install);
    root_content.append(&top);

    // ---- 版本降级警告:系统已装更新版本,禁止安装此较低版本 ----
    let warning = Label::new(None);
    warning.add_css_class("deb-warning");
    warning.set_xalign(0.0);
    warning.set_wrap(true);
    warning.set_visible(blocked);
    if let DebAction::Downgrade(iv) = &action {
        warning.set_label(&i18n::t("deb_downgrade_warning").replace("{version}", iv));
    }
    root_content.append(&warning);

    // ---- 滚动区:信息(单列)+ 描述,只保留垂直滚动 ----
    let scroll = ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);

    let info_content = Box::new(Orientation::Vertical, 8);
    info_content.set_margin_top(4);

    let info_box = Box::new(Orientation::Vertical, 4);
    deb_row(&info_box, "detail_maintainer", &info.maintainer);
    deb_row(&info_box, "detail_arch", &info.architecture);
    deb_row(
        &info_box,
        "detail_installed_size",
        &crate::detail_page::format_size(info.installed_size.saturating_mul(1024)),
    );
    deb_row(
        &info_box,
        "detail_package_size",
        &crate::detail_page::format_size(info.file_size),
    );
    deb_row(&info_box, "deb_source", path);
    deb_row(&info_box, "detail_homepage", &info.homepage);
    deb_row(&info_box, "detail_deps", &info.depends);
    info_content.append(&info_box);

    info_content.append(&Separator::new(Orientation::Horizontal));
    let desc_label = Label::new(Some(i18n::t("detail_description")));
    desc_label.add_css_class("about-info-label");
    desc_label.set_xalign(0.0);
    info_content.append(&desc_label);
    let desc = Label::new(Some(if info.description.is_empty() {
        "—"
    } else {
        &info.description
    }));
    desc.add_css_class("about-desc");
    desc.set_wrap(true);
    desc.set_xalign(0.0);
    desc.set_selectable(true);
    info_content.append(&desc);

    scroll.set_child(Some(&info_content));
    root_content.append(&scroll);

    // ---- 底部:关闭 ----
    let close_row = Box::new(Orientation::Horizontal, 8);
    close_row.set_halign(Align::End);
    let close = Button::with_label(i18n::t("op_close"));
    close.add_css_class("ghost-btn");
    close_row.append(&close);
    root_content.append(&close_row);

    dialog.set_child(Some(&root_content));
    close.connect_clicked({
        let d = dialog.clone();
        move |_| { d.close(); }
    });
    // on_installed 只能触发一次,用 RefCell 包装供 Fn 闭包取用
    let on_installed = Rc::new(RefCell::new(Some(on_installed)));
    let op_label = match &action {
        DebAction::Upgrade => i18n::t("update").to_string(),
        _ => i18n::t("install").to_string(),
    };
    install.connect_clicked({
        let d = dialog.clone();
        let path = path.to_string();
        let package = info.package.clone();
        let win2 = win.clone();
        let cb = on_installed.clone();
        move |_| {
            d.close();
            let title = format!("{}: {package}", op_label);
            let args = vec!["install", "-y", path.as_str()];
            if let Some(cb) = cb.borrow_mut().take() {
                run_op_dialog(win2.as_ref(), &title, &args, cb);
            }
        }
    });

    if let Some(w) = &win {
        dialog.present(Some(w));
    } else {
        dialog.present(None::<&adw::ApplicationWindow>);
    }
}

/// deb 读取失败提示框(避免静默无反应)
fn show_deb_error(win: Option<&adw::ApplicationWindow>, path: &str) {
    let dialog = adw::AlertDialog::builder()
        .heading(i18n::t("deb_open_failed"))
        .body(path)
        .build();
    dialog.add_response("close", i18n::t("op_close"));
    dialog.set_response_appearance("close", adw::ResponseAppearance::Suggested);
    if let Some(w) = win {
        dialog.present(Some(w));
    } else {
        dialog.present(None::<&adw::ApplicationWindow>);
    }
}

/// 信息行:左侧灰色标签 + 右侧可换行值(单列)
fn deb_row(parent: &Box, key: &str, value: &str) {
    let row = Box::new(Orientation::Horizontal, 10);
    row.set_hexpand(true);

    let label = Label::new(Some(i18n::t(key)));
    label.add_css_class("about-info-label");
    label.set_xalign(0.0);
    label.set_valign(Align::Start);
    label.set_width_chars(14);

    let val = Label::new(Some(if value.is_empty() { "—" } else { value }));
    val.add_css_class("about-info-value");
    val.set_xalign(0.0);
    val.set_selectable(true);
    val.set_wrap(true);

    row.append(&label);
    row.append(&val);
    parent.append(&row);
}

/// 关于对话框(GNOME 风格:使用 adw::AboutWindow)
pub fn show_about(parent: &adw::ApplicationWindow) {
    let about = adw::AboutWindow::builder()
        .transient_for(parent)
        .modal(true)
        .application_name(i18n::t("app_name"))
        .application_icon(APP_ICON_NAME)
        .developer_name("liangzhaoyuan12")
        .version(env!("CARGO_PKG_VERSION"))
        .developers(vec!["liangzhaoyuan12"])
        .copyright("© 2024 liangzhaoyuan12")
        .license_type(gtk::License::MitX11)
        .website("https://github.com/liangzhaoyuan12/apt-manager")
        .issue_url("https://github.com/liangzhaoyuan12/apt-manager/issues")
        .build();
    about.present();
}

/// 把轮询到的输出行追加到文本框;视图停留在底部时自动跟随最新输出。
/// 若用户主动向上翻阅,则不强行拉回,避免打断阅读历史输出。
fn append_op_lines(text_view: &TextView, line_rx: &std::sync::mpsc::Receiver<String>) {
    // 插入前先判断是否贴底(插入后 upper 会变化)
    let vadj = text_view.vadjustment();
    let follow = vadj.as_ref().map_or(true, |a| {
        a.value() + a.page_size() >= a.upper() - 24.0
    });

    let buf = text_view.buffer();
    let mut appended = false;
    while let Ok(line) = line_rx.try_recv() {
        let mut end = buf.end_iter();
        buf.insert(&mut end, &format!("{line}\n"));
        appended = true;
    }

    if appended && follow {
        // 等布局更新后再滚动,确保能真正滚到最后一行
        let view = text_view.clone();
        glib::idle_add_local_once(move || {
            let buf = view.buffer();
            let mut end = buf.end_iter();
            view.scroll_to_iter(&mut end, 0.0, true, 0.0, 1.0);
        });
    }
}

/// 执行操作对话框:弹窗显示 apt-get 输出,结束后回调
pub fn run_op_dialog(
    parent: Option<&adw::ApplicationWindow>,
    title: &str,
    args: &[&str],
    on_finished: impl Fn() + 'static,
) {
    let dialog = adw::Dialog::new();
    dialog.set_title(title);
    dialog.set_content_width(560);
    dialog.set_content_height(360);
    dialog.add_css_class("op-dialog");

    let content = Box::new(Orientation::Vertical, 10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);

    let top = Box::new(Orientation::Horizontal, 8);
    let spinner = Spinner::new();
    spinner.set_size_request(20, 20);
    spinner.start();
    let status = Label::new(Some(i18n::t("op_running")));
    status.add_css_class("loading-label");
    top.append(&spinner);
    top.append(&status);

    let text_view = TextView::new();
    text_view.set_editable(false);
    text_view.set_monospace(true);
    text_view.set_cursor_visible(false);
    text_view.set_wrap_mode(gtk::WrapMode::WordChar);
    text_view.set_vexpand(true);
    text_view.add_css_class("op-output");

    let scrolled = ScrolledWindow::new();
    scrolled.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
    scrolled.set_child(Some(&text_view));
    scrolled.set_vexpand(true);

    let close_btn = Button::with_label(i18n::t("op_close"));
    close_btn.add_css_class("ghost-btn");
    close_btn.set_halign(Align::End);
    close_btn.set_sensitive(false);

    content.append(&top);
    content.append(&scrolled);
    content.append(&close_btn);
    dialog.set_child(Some(&content));

    if let Some(p) = parent {
        dialog.present(Some(p));
    } else {
        dialog.present(None::<&adw::ApplicationWindow>);
    }

    // 输出追加到文本框:后台线程写 mpsc,主循环 timeout 轮询刷新
    let (line_tx, line_rx) = std::sync::mpsc::channel::<String>();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();

    let on_line = move |line: String| {
        let _ = line_tx.send(line);
    };

    let on_done = move |ok: bool| {
        let _ = done_tx.send(ok);
    };

    let args = args.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    run_apt_op(args, on_line, on_done);

    // 操作结束标志:done 源置位后,输出源再 drain 一次即停止,
    // 避免每次操作都永久泄漏一个 40ms 轮询源
    let done_flag = Arc::new(AtomicBool::new(false));

    // 主循环轮询输出行
    let view = text_view.clone();
    let df = done_flag.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
        append_op_lines(&view, &line_rx);
        if df.load(Ordering::Relaxed) {
            // 操作已结束:drain 剩余行后停止本源
            return glib::ControlFlow::Break;
        }
        glib::ControlFlow::Continue
    });

    // 主循环轮询完成状态
    let df = done_flag.clone();
    let status = status.clone();
    let spinner = spinner.clone();
    let close_btn = close_btn.clone();
    let dialog = dialog.clone();
    glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
        match done_rx.try_recv() {
            Ok(ok) => {
                df.store(true, Ordering::Relaxed);
                spinner.stop();
                if ok {
                    status.set_text(i18n::t("op_done"));
                    status.add_css_class("badge-installed");
                } else {
                    status.set_text(i18n::t("op_failed"));
                    status.add_css_class("badge-upgradable");
                }
                close_btn.set_sensitive(true);
                let d = dialog.clone();
                close_btn.connect_clicked(move |_| {
                    d.close();
                });
                on_finished();
                glib::ControlFlow::Break
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => glib::ControlFlow::Break,
        }
    });
}

/// autoremove 包列表选择对话框:显示要删除的包,用户可勾选保留哪些。
/// on_confirm 回调时传入需要删除的包名列表(已排除用户保留的)。
pub fn show_autoremove_dialog(
    parent: Option<&adw::ApplicationWindow>,
    packages: Vec<String>,
    on_confirm: impl Fn(Vec<String>) + 'static,
) {
    if packages.is_empty() {
        // 没有需要删除的包
        let dialog = adw::AlertDialog::builder()
            .heading(i18n::t("auto_remove"))
            .body(i18n::t("autoremove_no_packages"))
            .build();
        dialog.add_response("ok", i18n::t("confirm"));
        if let Some(w) = parent {
            dialog.present(Some(w));
        } else {
            dialog.present(None::<&adw::ApplicationWindow>);
        }
        return;
    }

    let dialog = adw::Dialog::new();
    dialog.set_title(i18n::t("auto_remove"));
    dialog.set_content_width(480);
    dialog.set_content_height(400);
    dialog.add_css_class("about-dialog");

    let content = Box::new(Orientation::Vertical, 10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);

    // 说明文字
    let hint = Label::new(Some(i18n::t("autoremove_hint")));
    hint.set_xalign(0.0);
    hint.set_wrap(true);
    content.append(&hint);

    // 包列表(带复选框)
    let scroll = ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_vexpand(true);

    let list_box = gtk::ListBox::new();
    list_box.set_selection_mode(gtk::SelectionMode::None);
    list_box.add_css_class("boxed-list");

    // 为每个包创建一个带复选框的行
    let checkboxes: Vec<gtk::CheckButton> = packages
        .iter()
        .map(|pkg| {
            let row = adw::ActionRow::new();
            row.set_title(pkg);

            let check = gtk::CheckButton::new();
            check.set_active(true); // 默认选中(将被删除)
            row.add_suffix(&check);
            row.set_activatable_widget(Some(&check));

            list_box.append(&row);
            check
        })
        .collect();

    scroll.set_child(Some(&list_box));
    content.append(&scroll);

    // 按钮栏
    let btns = Box::new(Orientation::Horizontal, 8);
    btns.set_halign(Align::End);

    let cancel_btn = Button::with_label(i18n::t("cancel"));
    let remove_btn = Button::with_label(i18n::t("auto_remove"));
    remove_btn.add_css_class("suggested-action");
    remove_btn.add_css_class("destructive-action");

    btns.append(&cancel_btn);
    btns.append(&remove_btn);
    content.append(&btns);

    dialog.set_child(Some(&content));

    // 取消按钮
    cancel_btn.connect_clicked({
        let d = dialog.clone();
        move |_| {
            d.close();
        }
    });

    // 删除按钮:收集选中的包,回调后关闭
    let d = dialog.clone();
    let pkgs = packages.clone();
    remove_btn.connect_clicked(move |_| {
        let selected: Vec<String> = pkgs
            .iter()
            .zip(checkboxes.iter())
            .filter(|(_, check)| check.is_active())
            .map(|(pkg, _)| pkg.clone())
            .collect();
        on_confirm(selected);
        d.close();
    });

    // ESC/关闭 → 取消
    dialog.connect_close_attempt({
        move |d| {
            d.close();
        }
    });

    if let Some(w) = parent {
        dialog.present(Some(w));
    } else {
        dialog.present(None::<&adw::ApplicationWindow>);
    }
}

/// Debian 源管理对话框:显示当前 non-free 状态,可开关。
pub fn show_sources_dialog(parent: &adw::ApplicationWindow, on_done: impl Fn() + 'static) {
    let repos = crate::sources::parse_sources();

    if repos.is_empty() {
        let dialog = adw::AlertDialog::builder()
            .heading(i18n::t("sources_title"))
            .body(i18n::t("sources_no_repos"))
            .build();
        dialog.add_response("ok", i18n::t("confirm"));
        dialog.present(Some(parent));
        return;
    }

    // 检测当前 non-free 状态:只要有任意一个仓库有 non-free 就算开启
    let currently_enabled = repos.iter().any(|r| r.has_non_free);

    let dialog = adw::Dialog::new();
    dialog.set_title(i18n::t("sources_title"));
    dialog.set_content_width(480);
    dialog.add_css_class("about-dialog");

    let content = Box::new(Orientation::Vertical, 10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);

    // 说明文字
    let hint = Label::new(Some(i18n::t("sources_hint")));
    hint.set_xalign(0.0);
    hint.set_wrap(true);
    content.append(&hint);

    // 当前状态
    let status_text = if currently_enabled {
        i18n::t("sources_status_enabled")
    } else {
        i18n::t("sources_status_disabled")
    };
    let status = Label::new(Some(status_text));
    status.set_xalign(0.0);
    status.add_css_class("heading");
    content.append(&status);

    // non-free 开关
    let switch_row = adw::SwitchRow::builder()
        .title(i18n::t("sources_non_free"))
        .active(currently_enabled)
        .build();
    content.append(&switch_row);

    // non-free-firmware 开关
    let has_firmware = repos.iter().any(|r| r.has_non_free_firmware);
    let firmware_row = adw::SwitchRow::builder()
        .title(i18n::t("sources_non_free_firmware"))
        .active(has_firmware)
        .build();
    content.append(&firmware_row);

    // 按钮栏
    let btns = Box::new(Orientation::Horizontal, 8);
    btns.set_halign(Align::End);
    btns.set_margin_top(10);

    let cancel_btn = Button::with_label(i18n::t("cancel"));
    let apply_btn = Button::with_label(i18n::t("sources_apply"));
    apply_btn.add_css_class("suggested-action");

    btns.append(&cancel_btn);
    btns.append(&apply_btn);
    content.append(&btns);

    dialog.set_child(Some(&content));

    // 取消按钮
    cancel_btn.connect_clicked({
        let d = dialog.clone();
        move |_| {
            d.close();
        }
    });

    // 应用按钮
    let d = dialog.clone();
    let p = parent.clone();
    let repos_clone = repos.clone();
    apply_btn.connect_clicked(move |_| {
        let enable_non_free = switch_row.is_active();
        let enable_firmware = firmware_row.is_active();

        // 生成新的源配置
        let new_content = generate_sources_with_options(&repos_clone, enable_non_free, enable_firmware);

        // 应用并刷新
        let (success, msg) = crate::sources::apply_sources(&new_content);

        // 显示结果
        let result_dialog = adw::AlertDialog::builder()
            .heading(if success {
                i18n::t("sources_apply_success")
            } else {
                i18n::t("sources_apply_failed")
            })
            .body(&msg)
            .build();
        result_dialog.add_response("ok", i18n::t("confirm"));
        result_dialog.present(Some(&p));

        if success {
            on_done();
        }
        d.close();
    });

    dialog.present(Some(parent));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// .deb 版本关系判定:覆盖未安装/同版本/升级/降级及 dpkg 版本规则边界
    #[test]
    fn deb_action_by_version() {
        assert!(matches!(deb_action("1.0", None), DebAction::Install));
        // 版本相同视为重装,保持原有安装能力
        assert!(matches!(deb_action("1.0", Some("1.0")), DebAction::Install));
        // 待装版本更高 → 更新
        assert!(matches!(deb_action("2.0", Some("1.0")), DebAction::Upgrade));
        // 待装版本更低 → 禁用,并带出系统已装版本用于提示
        match deb_action("1.0", Some("2.0")) {
            DebAction::Downgrade(v) => assert_eq!(v, "2.0"),
            other => panic!("expected Downgrade, got {other:?}"),
        }
        // dpkg 规则:~rc 比正式版小
        assert!(matches!(deb_action("1.0~rc1", Some("1.0")), DebAction::Downgrade(_)));
        assert!(matches!(deb_action("1.0", Some("1.0~rc1")), DebAction::Upgrade));
        // epoch 优先于版本串
        assert!(matches!(deb_action("1:1.0", Some("2.0")), DebAction::Upgrade));
    }
}

/// 生成带选项的源配置
fn generate_sources_with_options(
    repos: &[crate::sources::RepoStatus],
    enable_non_free: bool,
    enable_firmware: bool,
) -> String {
    let mut output = String::new();

    for repo in repos {
        let mut components = repo.components.clone();

        // 处理 non-free
        if enable_non_free {
            if !components.contains(&"non-free".to_string()) {
                components.push("non-free".to_string());
            }
        } else {
            components.retain(|c| c != "non-free");
        }

        // 处理 non-free-firmware
        if enable_firmware {
            if !components.contains(&"non-free-firmware".to_string()) {
                components.push("non-free-firmware".to_string());
            }
        } else {
            components.retain(|c| c != "non-free-firmware");
        }

        // 按标准顺序排列
        components.sort_by(|a, b| {
            let order = |s: &str| match s {
                "main" => 0,
                "contrib" => 1,
                "non-free" => 2,
                "non-free-firmware" => 3,
                _ => 4,
            };
            order(a).cmp(&order(b))
        });

        let line = format!(
            "deb {} {} {}\n",
            repo.uri,
            repo.distribution,
            components.join(" ")
        );
        output.push_str(&line);
    }

    output
}
