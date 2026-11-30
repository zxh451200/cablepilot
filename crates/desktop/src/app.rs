//! 主窗口：保存当前页面和全局状态，按页面调用各页面渲染。
//! 业务操作都走 `backend.rs` 的 WorkspaceBackend，这里不写业务规则。

use crate::actions::{
    CloseWorkspaceTab, NextWorkspaceTab, OpenCommandPalette, PreviousWorkspaceTab, QuitApp,
    RefreshWorkspace, ToggleSidebar,
};
use crate::backend::{SoloBackend, WorkspaceBackend};
use crate::backup::{self, AutoBackupState};
use crate::business_pending::PairingState;
use crate::config::{self, LocalConfig};
use crate::theme;
use crate::views::setup_wizard;
use crate::views::setup_wizard::state::WizardState;
use crate::workbench::{Tab, Workbench};
use cablepilot_core::domain::deployment::DeploymentMode;
use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::WindowExt as _;
use gpui_kit::*;
use std::sync::Arc;
use tokio::runtime::Handle;
use tokio::sync::Notify;

pub enum Page {
    SetupWizard,
    Workbench,
    /// Business 配对页（未配对或配对失败时）。
    BusinessPending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DataOperation {
    #[default]
    Idle,
    BackingUp,
    Restoring,
}

pub struct CablePilotApp {
    pub(crate) runtime: Handle,
    pub page: Page,
    pub wizard: WizardState,
    pub workbench: Option<Workbench>,
    pub pairing: Option<PairingState>,
    pub error: Option<SharedString>,
    pub(crate) auto_backup: AutoBackupState,
    pub(crate) data_operation: DataOperation,
    pub(crate) diagnostics_busy: bool,
    pub(crate) license_status: crate::license::LicenseStatus,
    pub(crate) license_loaded: bool,
    pub(crate) license_load_started: bool,
    pub(crate) update: crate::update::UpdateState,
    auto_backup_task_started: bool,
    auto_backup_wakeup: Arc<Notify>,
    _window_subscription: Option<Subscription>,
}

impl CablePilotApp {
    pub fn new(runtime: Handle) -> Self {
        let mut app = Self {
            runtime,
            page: Page::SetupWizard,
            wizard: WizardState::default(),
            workbench: None,
            pairing: None,
            error: None,
            auto_backup: AutoBackupState::default(),
            data_operation: DataOperation::Idle,
            diagnostics_busy: false,
            license_status: crate::license::LicenseStatus::default(),
            license_loaded: false,
            license_load_started: false,
            update: crate::update::UpdateState::default(),
            auto_backup_task_started: false,
            auto_backup_wakeup: Arc::new(Notify::new()),
            _window_subscription: None,
        };
        let config = config::load();
        match config.as_ref().map(|c| c.mode) {
            Some(DeploymentMode::Solo) => app.open_solo(),
            Some(DeploymentMode::Business) => app.open_business(config.unwrap().business),
            None => {}
        }
        app
    }

    pub fn track_window_bounds(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._window_subscription = Some(cx.observe_window_bounds(window, |_, window, _| {
            let (bounds, maximized) = match window.window_bounds() {
                WindowBounds::Windowed(bounds) => (bounds, false),
                WindowBounds::Maximized(bounds) => (bounds, true),
                WindowBounds::Fullscreen(bounds) => (bounds, false),
            };
            let _ = config::save_window_state(config::WindowState {
                x: f32::from(bounds.origin.x),
                y: f32::from(bounds.origin.y),
                width: f32::from(bounds.size.width),
                height: f32::from(bounds.size.height),
                maximized,
            });
        }));
    }

    /// 打开（首次则创建）本机 SQLite 账套。
    /// 本机 SQLite 查询很快，这里直接等待结果；耗时操作以后改成后台任务。
    pub fn open_solo(&mut self) {
        self.workbench = None;
        self.pairing = None;
        self.error = None;
        let result = self
            .runtime
            .block_on(async { SoloBackend::open(&config::database_path()).await });
        match result {
            Ok((backend, data)) => {
                let workbench = Workbench::new(self.runtime.clone(), backend, data, "仅此电脑使用");
                self.workbench = Some(workbench);
                self.page = Page::Workbench;
                self.error = None;
            }
            Err(e) => {
                self.error = Some(format!("无法打开本机数据：{e}").into());
                self.page = Page::SetupWizard;
            }
        }
    }

    /// Business 模式启动：已配对过就直接连服务器；没配对（或连接失败）就显示配对页。
    pub(crate) fn open_business(&mut self, server_config: Option<crate::backend::ServerConfig>) {
        self.workbench = None;
        self.pairing = None;
        self.error = None;
        let Some(server_config) = server_config else {
            self.error = Some("未找到企业服务器连接信息，请重新配对。".into());
            self.pairing = Some(PairingState::default());
            self.page = Page::BusinessPending;
            return;
        };
        let backend = Arc::new(crate::backend::BusinessBackend::new(server_config.clone()));
        let result = self.runtime.block_on(backend.load());
        match result {
            Ok(data) => {
                let workbench =
                    Workbench::new(self.runtime.clone(), backend, data, "已连接企业服务器");
                self.workbench = Some(workbench);
                self.page = Page::Workbench;
            }
            Err(e) => {
                self.error = Some(format!("上次连接的服务器无法访问：{e}。请重新配对。").into());
                self.pairing = Some(PairingState::default());
                self.page = Page::BusinessPending;
            }
        }
    }

    pub fn open_tab(&mut self, tab: Tab) {
        let Some(workbench) = self.workbench.as_mut() else {
            return;
        };
        if workbench.reel_asset_form.unknown_write.is_some() {
            workbench.set_error("请先重试结果未知的盘具写请求，再切换页面");
            return;
        }
        if !tab.is_available(&workbench.access) {
            workbench.set_error("当前账号无权使用此功能，请联系管理员分配角色。");
            return;
        }
        if !workbench.open_tabs.contains(&tab) {
            workbench.open_tabs.push(tab);
        }
        workbench.tab = tab;
        workbench.error = None;
        workbench.notice = None;
    }

    pub fn close_tab(&mut self) {
        let Some(workbench) = self.workbench.as_mut() else {
            return;
        };
        if workbench.reel_asset_form.unknown_write.is_some() {
            workbench.set_error("请先重试结果未知的盘具写请求，再关闭页面");
            return;
        }
        if workbench.open_tabs.len() == 1 {
            workbench.set_notice("至少保留一个工作标签");
            return;
        }
        let current = workbench
            .open_tabs
            .iter()
            .position(|tab| *tab == workbench.tab)
            .unwrap_or(0);
        workbench.open_tabs.remove(current);
        workbench.tab = workbench.open_tabs[current.min(workbench.open_tabs.len() - 1)];
        workbench.error = None;
        workbench.notice = None;
    }

    pub fn switch_tab(&mut self, offset: isize) {
        let Some(workbench) = self.workbench.as_mut() else {
            return;
        };
        if workbench.reel_asset_form.unknown_write.is_some() {
            workbench.set_error("请先重试结果未知的盘具写请求，再切换页面");
            return;
        }
        let current = workbench
            .open_tabs
            .iter()
            .position(|tab| *tab == workbench.tab)
            .unwrap_or(0);
        let len = workbench.open_tabs.len() as isize;
        let next = (current as isize + offset).rem_euclid(len) as usize;
        workbench.tab = workbench.open_tabs[next];
        workbench.error = None;
        workbench.notice = None;
    }

    pub fn toggle_sidebar(&mut self) {
        if let Some(workbench) = self.workbench.as_mut() {
            workbench.sidebar_collapsed = !workbench.sidebar_collapsed;
        }
    }

    pub fn refresh_workspace(&mut self) {
        if let Some(workbench) = self.workbench.as_mut() {
            workbench.refresh();
        }
    }

    pub fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.workbench.is_none() || window.has_active_dialog(cx) {
            return;
        }
        let available_tabs: std::rc::Rc<Vec<Tab>> = std::rc::Rc::new(
            self.workbench
                .as_ref()
                .map(|workbench| {
                    Tab::all()
                        .into_iter()
                        .filter(|tab| tab.is_available(&workbench.access))
                        .collect()
                })
                .unwrap_or_default(),
        );
        let confirm_tabs = available_tabs.clone();
        let state = cx.new(|cx| CommandState::new(window, cx));
        let confirm_view = cx.weak_entity();
        let palette_state = state.clone();

        window.open_dialog(cx, move |dialog, _window, _cx| {
            let confirm_view = confirm_view.clone();
            dialog
                .title("搜索功能")
                .width(px(560.))
                .margin_top(px(72.))
                .child(
                    Command::new(&palette_state)
                        .placeholder("输入功能名称…")
                        .group(
                            CommandGroup::new().label("打开功能").items(
                                available_tabs
                                    .iter()
                                    .copied()
                                    .enumerate()
                                    .map(|(index, tab)| {
                                        CommandItem::new()
                                            .label(tab.label())
                                            .icon(tab.icon())
                                            .keywords([format!("打开 {}", index + 1)])
                                    }),
                            ),
                        )
                        .group(
                            CommandGroup::new()
                                .label("工作区命令")
                                .item(CommandItem::new().label("刷新数据").keywords(["F5"]))
                                .item(
                                    CommandItem::new()
                                        .label("显示或隐藏导航栏")
                                        .keywords(["侧栏", "Ctrl+B"]),
                                )
                                .item(
                                    CommandItem::new()
                                        .label("关闭当前工作标签")
                                        .keywords(["Ctrl+W"]),
                                ),
                        )
                        .on_confirm({
                            let confirm_tabs = confirm_tabs.clone();
                            move |index, window, cx| {
                                match (index.section, index.row) {
                                    (0, row) => {
                                        if let Some(tab) = confirm_tabs.get(row).copied() {
                                            let _ = confirm_view.update(cx, |app, cx| {
                                                app.open_tab(tab);
                                                cx.notify();
                                            });
                                        }
                                    }
                                    (1, 0) => {
                                        let _ = confirm_view.update(cx, |app, cx| {
                                            app.refresh_workspace();
                                            cx.notify();
                                        });
                                    }
                                    (1, 1) => {
                                        let _ = confirm_view.update(cx, |app, cx| {
                                            app.toggle_sidebar();
                                            cx.notify();
                                        });
                                    }
                                    (1, 2) => {
                                        let _ = confirm_view.update(cx, |app, cx| {
                                            app.close_tab();
                                            cx.notify();
                                        });
                                    }
                                    _ => {}
                                }
                                window.close_dialog(cx);
                            }
                        })
                        .on_cancel(|window, cx| {
                            window.close_dialog(cx);
                        }),
                )
        });
        state.update(cx, |state, cx| state.focus(window, cx));
    }

    fn refresh_action(&mut self, _: &RefreshWorkspace, _: &mut Window, cx: &mut Context<Self>) {
        self.refresh_workspace();
        cx.notify();
    }

    fn command_action(
        &mut self,
        _: &OpenCommandPalette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_command_palette(window, cx);
    }

    fn close_tab_action(&mut self, _: &CloseWorkspaceTab, _: &mut Window, cx: &mut Context<Self>) {
        self.close_tab();
        cx.notify();
    }

    fn next_tab_action(&mut self, _: &NextWorkspaceTab, _: &mut Window, cx: &mut Context<Self>) {
        self.switch_tab(1);
        cx.notify();
    }

    fn previous_tab_action(
        &mut self,
        _: &PreviousWorkspaceTab,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.switch_tab(-1);
        cx.notify();
    }

    fn toggle_sidebar_action(&mut self, _: &ToggleSidebar, _: &mut Window, cx: &mut Context<Self>) {
        self.toggle_sidebar();
        cx.notify();
    }

    fn quit_action(&mut self, _: &QuitApp, _: &mut Window, cx: &mut Context<Self>) {
        cx.quit();
    }

    /// 向导里点“确认并继续”。先初始化成功，再写配置；失败时下次启动仍显示向导。
    pub fn confirm_mode(&mut self) {
        let mode = match self.wizard.confirm() {
            Some(mode) => mode,
            None => return,
        };
        match mode {
            DeploymentMode::Solo => {
                self.open_solo();
                if self.error.is_some() {
                    return;
                }
                if let Err(e) = config::save(&LocalConfig {
                    mode: DeploymentMode::Solo,
                    business: None,
                    solo_database: config::load().and_then(|config| config.solo_database),
                    solo_operator: config::current_solo_operator(),
                }) {
                    self.workbench = None;
                    self.page = Page::SetupWizard;
                    self.error = Some(format!("无法保存配置：{e}").into());
                }
            }
            DeploymentMode::Business => {
                // Solo 分支里 open_solo 已经写过配置；Business 的配置在配对成功后写入，
                // 所以这里先把使用方式落盘，防止用户配对到一半退出后再启动还停在向导。
                if let Err(e) = config::save(&LocalConfig {
                    mode: DeploymentMode::Business,
                    business: None,
                    solo_database: config::load().and_then(|config| config.solo_database),
                    solo_operator: config::current_solo_operator(),
                }) {
                    self.error = Some(format!("无法保存配置：{e}").into());
                    return;
                }
                self.page = Page::BusinessPending;
            }
        }
    }

    /// 设置页开启自动备份时立即唤醒；通知可缓存，不会漏掉尚未开始的下一次检查。
    pub(crate) fn request_auto_backup_check(&self) {
        self.auto_backup_wakeup.notify_one();
    }

    /// Solo 首次渲染时只启动一个调度任务。Business 和尚未确认使用方式时不启动。
    fn ensure_auto_backup_task(&mut self, cx: &mut Context<Self>) {
        if self.auto_backup_task_started {
            return;
        }
        let is_solo = config::load().is_some_and(|config| config.mode == DeploymentMode::Solo);
        if !is_solo {
            return;
        }
        self.auto_backup_task_started = true;
        let wakeup = self.auto_backup_wakeup.clone();
        let runtime = self.runtime.clone();
        cx.spawn(async move |view, cx| {
            loop {
                // SQLite 和文件操作全部离开 UI 线程；这里只等待结果并更新可见状态。
                let check = cx
                    .background_spawn(backup::check_scheduled_backup(runtime.clone()))
                    .await;
                let alive = view.update(cx, |app, cx| {
                    app.auto_backup.apply(check);
                    cx.notify();
                    true
                });
                if !matches!(alive, Ok(true)) {
                    return;
                }
                tokio::select! {
                    _ = wakeup.notified() => {}
                    _ = cx.background_executor().timer(backup::CHECK_INTERVAL) => {}
                }
            }
        })
        .detach();
    }
}

impl Render for CablePilotApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_auto_backup_task(cx);
        self.ensure_auto_update_check(cx);
        let page = match self.page {
            Page::SetupWizard => setup_wizard::render(self, window, cx).into_any_element(),
            Page::Workbench if self.workbench.is_some() => {
                crate::workbench::render(self, window, cx)
            }
            Page::Workbench => div().p_4().child("工作台未初始化").into_any_element(),
            Page::BusinessPending => crate::business_pending::render(self, window, cx),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_action(cx.listener(Self::refresh_action))
            .on_action(cx.listener(Self::command_action))
            .on_action(cx.listener(Self::close_tab_action))
            .on_action(cx.listener(Self::next_tab_action))
            .on_action(cx.listener(Self::previous_tab_action))
            .on_action(cx.listener(Self::toggle_sidebar_action))
            .on_action(cx.listener(Self::quit_action))
            .child(
                div()
                    .size_full()
                    .bg(theme::color(theme::BACKGROUND))
                    .text_color(theme::color(theme::TEXT))
                    .child(page),
            )
    }
}
