//! Business 模式配对 / 登录页。
//!
//! 两种进入方式（二选一）：
//! 1. 用户名 + 密码 → `POST /auth/login` 换会话令牌（推荐，日常使用）；
//! 2. 引导令牌（部署时 `CABLEPILOT_API_TOKEN`，等同 admin，用于首次配对和建用户）。
//!
//! 验证通过 = 能拿到企业信息和默认仓库；失败时错误原因直接显示在页面上。

use crate::app::CablePilotApp;
use crate::backend::WorkspaceBackend as _;
use crate::theme::{self, color};
use crate::{backend, config, secret_input};
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::*;
use std::sync::Arc;

pub struct PairingState {
    server_url: Option<Entity<InputState>>,
    api_token: Option<Entity<InputState>>,
    login_name: Option<Entity<InputState>>,
    password: Option<Entity<InputState>>,
    /// 页面上的错误（和全局 error 分开：使用方式还没走到工作台）。
    error: Option<SharedString>,
    /// 上次配对过的地址，创建输入框时预填（令牌和密码不回显）。
    prefill_url: String,
}

impl Default for PairingState {
    fn default() -> Self {
        // 读盘只发生在这里（页面第一次打开），不在每帧渲染里。
        let prefill_url = config::load()
            .and_then(|c| c.business)
            .map(|b| b.server_url)
            .unwrap_or_default();
        Self {
            server_url: None,
            api_token: None,
            login_name: None,
            password: None,
            error: None,
            prefill_url,
        }
    }
}

impl PairingState {
    fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.server_url.is_none() {
            let prefill = self.prefill_url.clone();
            self.server_url = Some(cx.new(|cx| {
                let state = InputState::new(window, cx).placeholder("如 http://192.168.1.10:8080");
                if prefill.is_empty() {
                    state
                } else {
                    state.default_value(prefill)
                }
            }));
        }
        if self.api_token.is_none() {
            self.api_token = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("首次部署时填写")
                    .masked(true)
            }));
        }
        if self.login_name.is_none() {
            self.login_name = Some(cx.new(|cx| InputState::new(window, cx).placeholder("登录名")));
        }
        if self.password.is_none() {
            self.password =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("密码").masked(true)));
        }
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    if app.pairing.is_none() {
        app.pairing = Some(PairingState::default());
    }
    let page_error = app
        .pairing
        .as_ref()
        .and_then(|s| s.error.clone())
        .or(app.error.clone());

    let Some(state) = app.pairing.as_mut() else {
        return div().into_any_element();
    };
    state.ensure(window, cx);
    let (Some(url_state), Some(token_state)) = (state.server_url.clone(), state.api_token.clone())
    else {
        return div().into_any_element();
    };
    let (Some(login_state), Some(password_state)) =
        (state.login_name.clone(), state.password.clone())
    else {
        return div().into_any_element();
    };

    let form_field =
        |label: &'static str, state: &Entity<InputState>, secret: bool, toggle_id: &'static str| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .gap_1()
                .text_size(px(12.5))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label)
                .child(if secret {
                    secret_input::secret_input(state, toggle_id, cx)
                        .w_full()
                        .text_size(px(13.))
                } else {
                    Input::new(state).w_full().text_size(px(13.))
                })
        };

    let mut body = div().flex().flex_col().gap_2().p_3().child(
        div()
            .text_size(px(12.5))
            .text_color(color(theme::TEXT_SECONDARY))
            .child("填写企业服务器地址，使用登录名和密码连接；首次部署可用引导令牌。"),
    );

    if let Some(error) = page_error {
        body = body.child(
            div()
                .px_2()
                .py_1()
                .text_size(px(13.))
                .border_1()
                .border_color(color(theme::WARNING))
                .bg(color(theme::WARNING))
                .child(error),
        );
    }

    body = body
        .child(form_field("服务器地址", &url_state, false, ""))
        .child(
            div()
                .flex()
                .flex_row()
                .gap_3()
                .child(form_field("登录名", &login_state, false, ""))
                .child(form_field(
                    "密码",
                    &password_state,
                    true,
                    "pairing-password-toggle",
                )),
        )
        .child(form_field(
            "引导令牌（首次部署，可留空）",
            &token_state,
            true,
            "pairing-token-toggle",
        ));

    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .child(
            div()
                .w_full()
                .max_w(px(620.))
                .flex()
                .flex_col()
                .bg(color(theme::SURFACE))
                .border_1()
                .border_color(color(theme::BORDER))
                .child(
                    div()
                        .px_3()
                        .py_2()
                        .text_size(px(15.))
                        .font_weight(FontWeight::BOLD)
                        .border_b_1()
                        .border_color(color(theme::BORDER))
                        .child("连接企业服务器"),
                )
                .child(body)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .px_3()
                        .py_2()
                        .border_t_1()
                        .border_color(color(theme::BORDER))
                        .child(
                            Button::new("pairing-connect")
                                .primary()
                                .compact()
                                .label("配对并进入")
                                .on_click(cx.listener(|app, _, _, cx| {
                                    pair_and_enter(app, cx);
                                })),
                        ),
                ),
        )
        .into_any_element()
}

/// 读取输入 → 登录或用引导令牌 → 验证连接 → 写配置并进入工作台。
fn pair_and_enter(app: &mut CablePilotApp, cx: &mut Context<CablePilotApp>) {
    let (server_url, api_token, login_name, password) = {
        let Some(state) = app.pairing.as_mut() else {
            return;
        };
        let url = state
            .server_url
            .as_ref()
            .map(|e| e.read(cx).value().to_string())
            .unwrap_or_default();
        // InputState::value() 读取底层原文；掩码只影响输入框的显示值。
        let token = state
            .api_token
            .as_ref()
            .map(|e| e.read(cx).value().to_string())
            .unwrap_or_default();
        let login = state
            .login_name
            .as_ref()
            .map(|e| e.read(cx).value().to_string())
            .unwrap_or_default();
        let password = state
            .password
            .as_ref()
            .map(|e| e.read(cx).value().to_string())
            .unwrap_or_default();
        (url, token, login, password)
    };

    let server_url = server_url.trim().trim_end_matches('/').to_string();

    let mut fail = |app: &mut CablePilotApp, text: String| {
        if let Some(state) = app.pairing.as_mut() {
            state.error = Some(text.into());
        }
        cx.notify();
    };

    if server_url.is_empty() {
        fail(app, "请填写服务器地址".to_string());
        return;
    }
    if !server_url.starts_with("http://") && !server_url.starts_with("https://") {
        fail(app, "服务器地址要以 http:// 或 https:// 开头".to_string());
        return;
    }

    // 令牌来源：登录（用户名 + 密码）优先，其次引导令牌。
    let runtime = app.runtime.clone();
    let server_config = if !login_name.trim().is_empty() {
        let outcome = match runtime.block_on(backend::BusinessBackend::login(
            &server_url,
            login_name.trim(),
            password.trim(),
        )) {
            Ok(outcome) => outcome,
            Err(e) => {
                fail(app, format!("登录失败：{e}"));
                return;
            }
        };
        backend::ServerConfig {
            server_url,
            api_token: outcome.token,
        }
    } else {
        let api_token = api_token.trim().to_string();
        if api_token.chars().count() < 32 {
            fail(
                app,
                "请填写用户名和密码登录，或粘贴至少 32 个字符的引导令牌".to_string(),
            );
            return;
        }
        backend::ServerConfig {
            server_url,
            api_token,
        }
    };

    let backend = Arc::new(backend::BusinessBackend::new(server_config.clone()));
    let load_result = runtime.block_on(backend.load());
    match load_result {
        Ok(data) => {
            // 先保存配置，再进入工作台；保存失败也允许继续用（下次启动重新配对）。
            if let Err(e) = config::save(&config::LocalConfig {
                mode: cablepilot_core::domain::deployment::DeploymentMode::Business,
                business: Some(server_config),
                solo_database: config::load().and_then(|config| config.solo_database),
                solo_operator: config::current_solo_operator(),
            }) {
                fail(app, format!("连接成功，但保存配置失败：{e}"));
                return;
            }
            let mut workbench = crate::workbench::Workbench::new(
                runtime.clone(),
                backend,
                data,
                "已连接企业服务器",
            );
            workbench.refresh();
            app.workbench = Some(workbench);
            app.pairing = None;
            app.page = crate::app::Page::Workbench;
            app.error = None;
            cx.notify();
        }
        Err(e) => fail(app, format!("配对失败：{e}")),
    }
}
