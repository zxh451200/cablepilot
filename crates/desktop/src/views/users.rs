//! 用户管理：账号列表、新建、状态、角色、授权、会话撤销和审计。
//!
//! 身份数据按需从 WorkspaceBackend 加载并缓存在本页；状态、角色和授权修改使用
//! 缓存中的最新 version 作为乐观锁版本。会话只展示 SessionInfo 的元数据。

use crate::app::CablePilotApp;
use crate::backend::{AuthorizationCatalog, NewUserInput, ReplaceAuthorizationInput};
use crate::secret_input::secret_input;
use crate::theme::{self, color};
use crate::workbench::{clear, field, finish_action, section_title, text_of, Workbench};
use cablepilot_core::domain::identity::{
    permission, AccessEffect, AuthorizationPolicy, AuthorizationSettings, DataScopeRule,
    FieldPermissionRule, ManagedUser, Role, ScopeType, SessionInfo, UserStatus,
};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::repository::AuditEvent;
use cablepilot_core::AppError;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthorizationSubject {
    User(Uuid),
    Role(Uuid),
}

#[derive(Debug, Clone, PartialEq)]
struct AuthorizationAttempt {
    policy: AuthorizationPolicy,
    expected_version: i64,
    reason: String,
    idempotency_key: String,
}

#[derive(Debug, Clone)]
struct AuthorizationEditor {
    subject: Option<AuthorizationSubject>,
    subject_label: String,
    catalog: Option<AuthorizationCatalog>,
    loaded: Option<AuthorizationSettings>,
    data_scopes: Vec<DataScopeRule>,
    field_permissions: Vec<FieldPermissionRule>,
    resource: Option<String>,
    scope_type: Option<String>,
    scope_key: Option<Entity<InputState>>,
    scope_effect: AccessEffect,
    field: Option<String>,
    field_effect: AccessEffect,
    reason: Option<Entity<InputState>>,
    conflict: bool,
    pending: Option<AuthorizationAttempt>,
}

impl Default for AuthorizationEditor {
    fn default() -> Self {
        Self {
            subject: None,
            subject_label: String::new(),
            catalog: None,
            loaded: None,
            data_scopes: Vec::new(),
            field_permissions: Vec::new(),
            resource: None,
            scope_type: None,
            scope_key: None,
            scope_effect: AccessEffect::Allow,
            field: None,
            field_effect: AccessEffect::Allow,
            reason: None,
            conflict: false,
            pending: None,
        }
    }
}

impl AuthorizationEditor {
    fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.scope_key.is_none() {
            self.scope_key =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder("对象 ID；owner 可留空或 *")
                }));
        }
        if self.reason.is_none() {
            self.reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必填，1–500 字符")));
        }
    }

    fn open(
        &mut self,
        subject: AuthorizationSubject,
        label: String,
        catalog: AuthorizationCatalog,
        settings: AuthorizationSettings,
    ) {
        self.subject = Some(subject);
        self.subject_label = label;
        self.catalog = Some(catalog);
        self.resource = None;
        self.scope_type = None;
        self.scope_effect = AccessEffect::Allow;
        self.field = None;
        self.field_effect = AccessEffect::Allow;
        self.apply_loaded(settings);
    }

    fn apply_loaded(&mut self, settings: AuthorizationSettings) {
        self.data_scopes = settings.policy.data_scopes.clone();
        self.field_permissions = settings.policy.field_permissions.clone();
        self.loaded = Some(settings);
        self.conflict = false;
        self.pending = None;
    }

    /// 从已加载策略复制，只替换本次允许编辑的两个向量。
    fn draft_policy(&self) -> AuthorizationPolicy {
        let mut policy = self
            .loaded
            .as_ref()
            .map(|settings| settings.policy.clone())
            .unwrap_or_default();
        policy.data_scopes = self.data_scopes.clone();
        policy.field_permissions = self.field_permissions.clone();
        policy
    }

    fn dirty(&self) -> bool {
        self.loaded
            .as_ref()
            .is_some_and(|settings| settings.policy != self.draft_policy())
    }

    fn add_data_scope(
        &mut self,
        resource: String,
        scope_type: String,
        scope_key: String,
        effect: AccessEffect,
    ) -> Result<(), AppError> {
        let resource = resource.trim().to_string();
        let scope_type_code = scope_type.trim().to_string();
        let scope_type = ScopeType::from_code(&scope_type_code)
            .ok_or_else(|| AppError::Validation(format!("未知范围类型 {scope_type_code}")))?;
        let scope_key = scope_key.trim().to_string();
        if scope_type == ScopeType::Tenant && !scope_key.is_empty() {
            return Err(AppError::Validation("租户范围不能指定对象 ID".into()));
        }
        let scope_key = (!scope_key.is_empty()).then_some(scope_key);
        let rule = DataScopeRule {
            resource,
            scope_type,
            scope_key,
            effect,
        };
        AuthorizationPolicy {
            data_scopes: vec![rule.clone()],
            ..AuthorizationPolicy::default()
        }
        .validate()?;
        if self.data_scopes.iter().any(|current| {
            current.resource == rule.resource
                && current.scope_type == rule.scope_type
                && current.scope_key == rule.scope_key
        }) {
            return Err(AppError::Validation("相同数据范围规则已存在".into()));
        }
        self.data_scopes.push(rule);
        self.pending = None;
        Ok(())
    }

    fn add_field_permission(
        &mut self,
        field: String,
        effect: AccessEffect,
    ) -> Result<(), AppError> {
        let rule = FieldPermissionRule {
            field: field.trim().to_string(),
            effect,
        };
        AuthorizationPolicy {
            field_permissions: vec![rule.clone()],
            ..AuthorizationPolicy::default()
        }
        .validate()?;
        if self
            .field_permissions
            .iter()
            .any(|current| current.field == rule.field)
        {
            return Err(AppError::Validation("相同字段权限规则已存在".into()));
        }
        self.field_permissions.push(rule);
        self.pending = None;
        Ok(())
    }

    fn remove_data_scope(&mut self, index: usize) {
        if index < self.data_scopes.len() {
            self.data_scopes.remove(index);
            self.pending = None;
        }
    }

    fn remove_field_permission(&mut self, index: usize) {
        if index < self.field_permissions.len() {
            self.field_permissions.remove(index);
            self.pending = None;
        }
    }

    fn mark_conflict(&mut self) {
        self.conflict = true;
    }

    fn prepare_save(&mut self, reason: &str) -> Result<ReplaceAuthorizationInput, AppError> {
        if self.conflict {
            return Err(AppError::Validation(
                "授权版本已变化，请先刷新后重新编辑".into(),
            ));
        }
        let reason = reason.trim().to_string();
        let length = reason.chars().count();
        if !(1..=500).contains(&length) {
            return Err(AppError::Validation("变更原因须为 1–500 个字符".into()));
        }
        let policy = self.draft_policy();
        policy.validate()?;
        if !self.dirty() {
            return Err(AppError::Validation("授权未变更".into()));
        }
        let expected_version = self
            .loaded
            .as_ref()
            .map(|settings| settings.version)
            .ok_or_else(|| AppError::Validation("授权尚未加载".into()))?;
        let idempotency_key = self
            .pending
            .as_ref()
            .filter(|attempt| {
                attempt.policy == policy
                    && attempt.expected_version == expected_version
                    && attempt.reason == reason
            })
            .map(|attempt| attempt.idempotency_key.clone())
            .unwrap_or_else(|| new_id().to_string());
        self.pending = Some(AuthorizationAttempt {
            policy: policy.clone(),
            expected_version,
            reason: reason.clone(),
            idempotency_key: idempotency_key.clone(),
        });
        Ok(ReplaceAuthorizationInput {
            policy,
            expected_version,
            reason,
            idempotency_key,
        })
    }
}

#[derive(Default)]
pub struct UsersForm {
    login_name: Option<Entity<InputState>>,
    display_name: Option<Entity<InputState>>,
    password: Option<Entity<InputState>>,
    users: Vec<ManagedUser>,
    roles: Vec<Role>,
    catalog_loaded: bool,
    selected_user: Option<Uuid>,
    new_role_codes: Vec<String>,
    role_codes: Vec<String>,
    role_draft_dirty: bool,
    authorization: AuthorizationEditor,
    sessions: Option<Vec<SessionInfo>>,
    audit: Option<Vec<AuditEvent>>,
}

impl UsersForm {
    /// InputState 需要 Window，首次渲染时创建。
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.login_name.is_none() {
            self.login_name = Some(cx.new(|cx| InputState::new(window, cx).placeholder("登录名")));
        }
        if self.display_name.is_none() {
            self.display_name =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("显示名")));
        }
        if self.password.is_none() {
            self.password = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("至少 8 位")
                    .masked(true)
            }));
        }
        self.authorization.ensure(window, cx);
    }

    fn select(&mut self, user: &ManagedUser) {
        self.selected_user = Some(user.id);
        self.role_codes = user.role_codes.clone();
        self.role_draft_dirty = false;
        self.sessions = None;
        self.audit = None;
    }

    fn sync_catalog(&mut self, users: Vec<ManagedUser>, roles: Vec<Role>) {
        self.users = users;
        self.roles = roles;
        self.catalog_loaded = true;

        let available: Vec<&str> = self
            .roles
            .iter()
            .map(|role| role.role_code.as_str())
            .collect();
        self.new_role_codes
            .retain(|code| available.contains(&code.as_str()));
        self.role_codes
            .retain(|code| available.contains(&code.as_str()));

        match self
            .selected_user
            .and_then(|id| self.users.iter().find(|user| user.id == id))
        {
            Some(user) if !self.role_draft_dirty => self.role_codes = user.role_codes.clone(),
            Some(_) => {}
            None => {
                self.selected_user = None;
                self.role_codes.clear();
                self.role_draft_dirty = false;
                self.sessions = None;
                self.audit = None;
            }
        }
        let subject_exists = match self.authorization.subject {
            Some(AuthorizationSubject::User(id)) => self.users.iter().any(|user| user.id == id),
            Some(AuthorizationSubject::Role(id)) => self.roles.iter().any(|role| role.id == id),
            None => true,
        };
        if !subject_exists {
            self.authorization = AuthorizationEditor::default();
        }
    }
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.users_form.ensure(window, cx);
    let solo = wb.backend.is_solo();
    if !wb.users_form.catalog_loaded {
        wb.users_form.catalog_loaded = true;
        if !solo {
            if let Err(error) = reload_catalog(wb) {
                wb.set_error(format!("读取用户失败：{error}"));
            }
        }
    }

    let form = &wb.users_form;
    let (Some(login_name), Some(display_name), Some(password)) = (
        form.login_name.clone(),
        form.display_name.clone(),
        form.password.clone(),
    ) else {
        return div().into_any_element();
    };
    let users = form.users.clone();
    let roles = form.roles.clone();
    let selected_user = form.selected_user;
    let new_role_codes = form.new_role_codes.clone();
    let role_codes = form.role_codes.clone();
    let sessions = form.sessions.clone();
    let audit = form.audit.clone();
    let authorization = form.authorization.clone();

    let selected = selected_user.and_then(|id| users.iter().find(|user| user.id == id).cloned());
    div()
        .id("identity-users")
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .text_size(px(13.))
        .when(solo, |view| {
            view.child(
                div()
                    .text_size(px(12.5))
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("用户/角色数据范围与字段权限仅在企业服务器模式支持"),
            )
        })
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(div().flex_1().child(section_title("用户管理")))
                .child(
                    Button::new("users-refresh")
                        .icon(IconName::RefreshCw)
                        .label("刷新")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.refresh();
                            if wb.error.is_none() {
                                let result = reload_catalog(wb);
                                finish_action(wb, "刷新用户", result, false);
                            }
                            cx.notify();
                        })),
                ),
        )
        .child(render_create(
            login_name,
            display_name,
            password,
            &roles,
            &new_role_codes,
            cx,
        ))
        .child(render_user_list(&users, selected_user, cx))
        .child(render_selected(
            selected,
            &users,
            &roles,
            &role_codes,
            sessions,
            audit,
            authorization.subject,
            cx,
        ))
        .child(render_role_list(&roles, authorization.subject, cx))
        .child(render_authorization(authorization, cx))
        .into_any_element()
}

fn render_create(
    login_name: Entity<InputState>,
    display_name: Entity<InputState>,
    password: Entity<InputState>,
    roles: &[Role],
    selected: &[String],
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_title("新建用户"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(field("登录名 *", &login_name, 150.))
                .child(field("显示名 *", &display_name, 210.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .w(px(110.))
                                .flex_shrink_0()
                                .text_size(px(12.5))
                                .text_right()
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child("密码 *"),
                        )
                        .child(
                            secret_input(&password, "users-password-toggle", cx)
                                .w(px(180.))
                                .text_size(px(13.)),
                        ),
                ),
        )
        .child(role_line("角色 *", roles, selected, "users-new-role", cx))
        .child(
            div().flex().flex_row().justify_end().child(
                Button::new("users-create")
                    .label("新建用户")
                    .primary()
                    .compact()
                    .on_click(cx.listener(move |app, _, window, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        let login_name = text_of(&wb.users_form.login_name, cx);
                        let display_name = text_of(&wb.users_form.display_name, cx);
                        let password = text_of(&wb.users_form.password, cx);
                        let login_name = login_name.trim();
                        let display_name = display_name.trim();
                        if login_name.is_empty() || display_name.is_empty() {
                            wb.set_error("登录名和显示名不能为空");
                            cx.notify();
                            return;
                        }
                        if password.chars().count() < 8 {
                            wb.set_error("密码至少 8 位");
                            cx.notify();
                            return;
                        }
                        let role_codes = available_role_codes(
                            &wb.users_form.new_role_codes,
                            &wb.users_form.roles,
                        );
                        if role_codes.is_empty() {
                            wb.set_error("请至少选择一个角色");
                            cx.notify();
                            return;
                        }
                        let input = NewUserInput {
                            login_name: login_name.to_string(),
                            display_name: display_name.to_string(),
                            password: password.to_string(),
                            role_codes,
                        };
                        let backend = wb.backend.clone();
                        let result = wb
                            .runtime
                            .block_on(async move { backend.create_managed_user(input).await });
                        let created = result.as_ref().ok().cloned();
                        if finish_and_reload(wb, "新建用户", result) {
                            clear(&mut wb.users_form.login_name, window, cx);
                            clear(&mut wb.users_form.display_name, window, cx);
                            clear(&mut wb.users_form.password, window, cx);
                            wb.users_form.new_role_codes.clear();
                            if let Some(user) = created {
                                wb.users_form.select(&user);
                            }
                        }
                        cx.notify();
                    })),
            ),
        )
        .into_any_element()
}

fn render_user_list(
    users: &[ManagedUser],
    selected_user: Option<Uuid>,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut table = div().flex().flex_col().child(table_row(
        vec![
            ("登录名".into(), Some(px(150.))),
            ("显示名".into(), Some(px(150.))),
            ("状态".into(), Some(px(72.))),
            ("角色".into(), None),
            ("版本".into(), Some(px(64.))),
            ("操作".into(), Some(px(64.))),
        ],
        true,
        None,
    ));
    for user in users {
        let user_id = user.id;
        let selected = selected_user == Some(user_id);
        let action = Button::new(SharedString::from(format!("users-select-{user_id}")))
            .label("查看")
            .compact()
            .when(selected, |button| button.primary())
            .when(!selected, |button| button.ghost())
            .on_click(cx.listener(move |app, _, _, cx| {
                let Some(wb) = app.workbench.as_mut() else {
                    return;
                };
                let Some(user) = wb
                    .users_form
                    .users
                    .iter()
                    .find(|user| user.id == user_id)
                    .cloned()
                else {
                    return;
                };
                wb.users_form.select(&user);
                cx.notify();
            }));
        let mut row = table_row(
            vec![
                (user.login_name.clone(), Some(px(150.))),
                (user.display_name.clone(), Some(px(150.))),
                (status_text(user.status).into(), Some(px(72.))),
                (role_text(&user.role_codes), None),
                (user.version.to_string(), Some(px(64.))),
            ],
            false,
            Some(action),
        );
        if selected {
            row = row.border_l_2().border_color(color(theme::ACCENT));
        }
        table = table.child(row);
    }
    if users.is_empty() {
        table = table.child(empty_row("暂无用户"));
    }
    table.into_any_element()
}

fn render_role_list(
    roles: &[Role],
    authorization_subject: Option<AuthorizationSubject>,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut table = div().flex().flex_col().child(table_row(
        vec![
            ("角色".into(), Some(px(180.))),
            ("编码".into(), Some(px(130.))),
            ("类型".into(), Some(px(72.))),
            ("版本".into(), Some(px(64.))),
            ("操作".into(), Some(px(64.))),
        ],
        true,
        None,
    ));
    for role in roles {
        let role_id = role.id;
        let active = authorization_subject == Some(AuthorizationSubject::Role(role_id));
        let action = Button::new(SharedString::from(format!("roles-authorization-{role_id}")))
            .label("授权")
            .compact()
            .when(active, |button| button.primary())
            .when(!active, |button| button.ghost())
            .on_click(cx.listener(move |app, _, window, cx| {
                let label = app.workbench.as_ref().and_then(|wb| {
                    wb.users_form
                        .roles
                        .iter()
                        .find(|role| role.id == role_id)
                        .map(|role| format!("角色 {}（{}）", role.role_name, role.role_code))
                });
                if let Some(label) = label {
                    load_authorization(app, AuthorizationSubject::Role(role_id), label, window, cx);
                }
            }));
        let row = table_row(
            vec![
                (role.role_name.clone(), Some(px(180.))),
                (role.role_code.clone(), Some(px(130.))),
                (
                    if role.is_builtin() {
                        "内置"
                    } else {
                        "自定义"
                    }
                    .into(),
                    Some(px(72.)),
                ),
                (role.version.to_string(), Some(px(64.))),
            ],
            false,
            Some(action),
        );
        table = table.child(if active {
            row.border_l_2().border_color(color(theme::ACCENT))
        } else {
            row
        });
    }
    if roles.is_empty() {
        table = table.child(empty_row("暂无角色"));
    }
    div()
        .flex()
        .flex_col()
        .gap_1()
        .mt_1()
        .child(section_title("角色授权"))
        .child(table)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_authorization(
    editor: AuthorizationEditor,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(subject) = editor.subject else {
        return div().into_any_element();
    };
    let Some(loaded) = editor.loaded.as_ref() else {
        return div().into_any_element();
    };
    let (Some(scope_key), Some(reason)) = (editor.scope_key.clone(), editor.reason.clone()) else {
        return div().into_any_element();
    };
    let catalog = editor.catalog.clone().unwrap_or_default();
    let conflict = editor.conflict;
    let dirty = editor.dirty();
    let version = loaded.version;
    let label = editor.subject_label.clone();
    let resource = editor.resource.clone();
    let scope_type = editor.scope_type.clone();
    let field = editor.field.clone();
    let scope_effect = editor.scope_effect;
    let field_effect = editor.field_effect;

    div()
        .id("identity-authorization")
        .flex()
        .flex_col()
        .gap_1()
        .mt_1()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .child(section_title(format!("授权 · {label} · v{version}"))),
                )
                .child(
                    Button::new("authorization-refresh")
                        .label("刷新授权")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(move |app, _, window, cx| {
                            load_authorization(app, subject, label.clone(), window, cx);
                        })),
                )
                .child(
                    Button::new("authorization-close")
                        .label("关闭")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.users_form.authorization = AuthorizationEditor::default();
                            clear(&mut wb.users_form.authorization.scope_key, window, cx);
                            clear(&mut wb.users_form.authorization.reason, window, cx);
                            cx.notify();
                        })),
                ),
        )
        .when(conflict, |view| {
            view.child(
                div()
                    .px_2()
                    .py_1()
                    .text_size(px(12.5))
                    .text_color(color(theme::WARNING))
                    .child("授权版本已变化，请刷新后重新编辑；不会自动重试。"),
            )
        })
        .child(render_scope_rules(&editor.data_scopes, conflict, cx))
        .child(render_field_rules(&editor.field_permissions, conflict, cx))
        .child(section_title("添加数据范围"))
        .child(authorization_choice_list(
            "资源",
            catalog.resources,
            resource,
            "authorization-resource",
            conflict,
            cx,
            set_authorization_resource,
        ))
        .child(authorization_choice_list(
            "范围类型",
            catalog.scope_types,
            scope_type,
            "authorization-scope-type",
            conflict,
            cx,
            set_authorization_scope_type,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(110.))
                        .flex_shrink_0()
                        .text_size(px(12.5))
                        .text_right()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("范围键"),
                )
                .child(
                    Input::new(&scope_key)
                        .w(px(320.))
                        .text_size(px(13.))
                        .disabled(conflict),
                ),
        )
        .child(effect_choice(
            "效果",
            scope_effect,
            "authorization-scope-effect",
            conflict,
            cx,
            set_authorization_scope_effect,
        ))
        .child(
            div().flex().flex_row().justify_end().child(
                Button::new("authorization-add-scope")
                    .label("添加数据范围")
                    .compact()
                    .disabled(conflict || editor.resource.is_none() || editor.scope_type.is_none())
                    .on_click(cx.listener(|app, _, _, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        let result =
                            (|| {
                                let resource =
                                    wb.users_form.authorization.resource.clone().ok_or_else(
                                        || AppError::Validation("请选择数据范围资源".into()),
                                    )?;
                                let scope_type =
                                    wb.users_form.authorization.scope_type.clone().ok_or_else(
                                        || AppError::Validation("请选择数据范围类型".into()),
                                    )?;
                                let key = text_of(&wb.users_form.authorization.scope_key, cx);
                                let effect = wb.users_form.authorization.scope_effect;
                                wb.users_form
                                    .authorization
                                    .add_data_scope(resource, scope_type, key, effect)
                            })();
                        report_authorization_draft(wb, "添加数据范围", result);
                        cx.notify();
                    })),
            ),
        )
        .child(section_title("添加字段权限"))
        .child(authorization_choice_list(
            "字段",
            catalog.fields,
            field,
            "authorization-field",
            conflict,
            cx,
            set_authorization_field,
        ))
        .child(effect_choice(
            "效果",
            field_effect,
            "authorization-field-effect",
            conflict,
            cx,
            set_authorization_field_effect,
        ))
        .child(
            div().flex().flex_row().justify_end().child(
                Button::new("authorization-add-field")
                    .label("添加字段权限")
                    .compact()
                    .disabled(conflict || editor.field.is_none())
                    .on_click(cx.listener(|app, _, _, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        let result =
                            (|| {
                                let field =
                                    wb.users_form.authorization.field.clone().ok_or_else(|| {
                                        AppError::Validation("请选择敏感字段".into())
                                    })?;
                                let effect = wb.users_form.authorization.field_effect;
                                wb.users_form
                                    .authorization
                                    .add_field_permission(field, effect)
                            })();
                        report_authorization_draft(wb, "添加字段权限", result);
                        cx.notify();
                    })),
            ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .w(px(110.))
                        .flex_shrink_0()
                        .text_size(px(12.5))
                        .text_right()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("变更原因 *"),
                )
                .child(
                    Input::new(&reason)
                        .w(px(420.))
                        .text_size(px(13.))
                        .disabled(conflict),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.))
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child(if dirty {
                            "有未保存修改"
                        } else {
                            "未修改"
                        }),
                )
                .child(
                    Button::new("authorization-save")
                        .label("保存授权")
                        .primary()
                        .compact()
                        .disabled(conflict || !dirty)
                        .on_click(cx.listener(|app, _, window, cx| {
                            save_authorization(app, window, cx);
                        })),
                ),
        )
        .into_any_element()
}

fn render_scope_rules(
    rules: &[DataScopeRule],
    conflict: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut table = div().flex().flex_col().child(table_row(
        vec![
            ("资源".into(), Some(px(170.))),
            ("范围类型".into(), Some(px(120.))),
            ("范围键".into(), None),
            ("效果".into(), Some(px(64.))),
            ("操作".into(), Some(px(64.))),
        ],
        true,
        None,
    ));
    for (index, rule) in rules.iter().enumerate() {
        table = table.child(table_row(
            vec![
                (rule.resource.clone(), Some(px(170.))),
                (rule.scope_type.as_code().into(), Some(px(120.))),
                (rule.scope_key.clone().unwrap_or_else(|| "—".into()), None),
                (rule.effect.as_code().into(), Some(px(64.))),
            ],
            false,
            Some(
                Button::new(SharedString::from(format!(
                    "authorization-delete-scope-{index}"
                )))
                .label("删除")
                .danger()
                .compact()
                .disabled(conflict)
                .on_click(cx.listener(move |app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if !wb.users_form.authorization.conflict {
                        wb.users_form.authorization.remove_data_scope(index);
                    }
                    cx.notify();
                })),
            ),
        ));
    }
    if rules.is_empty() {
        table = table.child(empty_row("暂无数据范围规则"));
    }
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_title("当前数据范围"))
        .child(table)
        .into_any_element()
}

fn render_field_rules(
    rules: &[FieldPermissionRule],
    conflict: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut table = div().flex().flex_col().child(table_row(
        vec![
            ("字段".into(), None),
            ("效果".into(), Some(px(72.))),
            ("操作".into(), Some(px(64.))),
        ],
        true,
        None,
    ));
    for (index, rule) in rules.iter().enumerate() {
        table = table.child(table_row(
            vec![
                (rule.field.clone(), None),
                (rule.effect.as_code().into(), Some(px(72.))),
            ],
            false,
            Some(
                Button::new(SharedString::from(format!(
                    "authorization-delete-field-{index}"
                )))
                .label("删除")
                .danger()
                .compact()
                .disabled(conflict)
                .on_click(cx.listener(move |app, _, _, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if !wb.users_form.authorization.conflict {
                        wb.users_form.authorization.remove_field_permission(index);
                    }
                    cx.notify();
                })),
            ),
        ));
    }
    if rules.is_empty() {
        table = table.child(empty_row("暂无字段权限规则"));
    }
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_title("当前字段权限"))
        .child(table)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn authorization_choice_list(
    label: &'static str,
    options: Vec<String>,
    selected: Option<String>,
    id_prefix: &'static str,
    disabled: bool,
    cx: &mut Context<CablePilotApp>,
    set_value: fn(&mut AuthorizationEditor, String),
) -> AnyElement {
    let mut buttons = div()
        .flex()
        .flex_1()
        .min_w_0()
        .flex_row()
        .flex_wrap()
        .gap_1()
        .max_h(px(88.));
    for (index, option) in options.iter().enumerate() {
        let value = option.clone();
        let active = selected.as_ref() == Some(&value);
        buttons = buttons.child(
            Button::new(SharedString::from(format!("{id_prefix}-{index}")))
                .label(option.clone())
                .compact()
                .disabled(disabled)
                .when(active, |button| button.primary())
                .when(!active, |button| button.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        if !wb.users_form.authorization.conflict {
                            set_value(&mut wb.users_form.authorization, value.clone());
                        }
                    }
                    cx.notify();
                })),
        );
    }
    if options.is_empty() {
        buttons = buttons.child(
            div()
                .text_size(px(12.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无选项"),
        );
    }
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(110.))
                .flex_shrink_0()
                .pt_0p5()
                .text_size(px(12.5))
                .text_right()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(
            buttons
                .overflow_y_scrollbar()
                .id(SharedString::from(format!("{id_prefix}-scroll"))),
        )
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn effect_choice(
    label: &'static str,
    selected: AccessEffect,
    id_prefix: &'static str,
    disabled: bool,
    cx: &mut Context<CablePilotApp>,
    set_value: fn(&mut AuthorizationEditor, AccessEffect),
) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .w(px(110.))
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_right()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(
            Button::new(SharedString::from(format!("{id_prefix}-allow")))
                .label("allow")
                .compact()
                .disabled(disabled)
                .when(selected == AccessEffect::Allow, |button| button.primary())
                .when(selected != AccessEffect::Allow, |button| button.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        if !wb.users_form.authorization.conflict {
                            set_value(&mut wb.users_form.authorization, AccessEffect::Allow);
                        }
                    }
                    cx.notify();
                })),
        )
        .child(
            Button::new(SharedString::from(format!("{id_prefix}-deny")))
                .label("deny")
                .compact()
                .disabled(disabled)
                .when(selected == AccessEffect::Deny, |button| button.primary())
                .when(selected != AccessEffect::Deny, |button| button.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        if !wb.users_form.authorization.conflict {
                            set_value(&mut wb.users_form.authorization, AccessEffect::Deny);
                        }
                    }
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn set_authorization_resource(editor: &mut AuthorizationEditor, value: String) {
    editor.resource = Some(value);
}

fn set_authorization_scope_type(editor: &mut AuthorizationEditor, value: String) {
    editor.scope_type = Some(value);
}

fn set_authorization_field(editor: &mut AuthorizationEditor, value: String) {
    editor.field = Some(value);
}

fn set_authorization_scope_effect(editor: &mut AuthorizationEditor, value: AccessEffect) {
    editor.scope_effect = value;
}

fn set_authorization_field_effect(editor: &mut AuthorizationEditor, value: AccessEffect) {
    editor.field_effect = value;
}

#[allow(clippy::too_many_arguments)]
fn render_selected(
    selected: Option<ManagedUser>,
    users: &[ManagedUser],
    roles: &[Role],
    role_codes: &[String],
    sessions: Option<Vec<SessionInfo>>,
    audit: Option<Vec<AuditEvent>>,
    authorization_subject: Option<AuthorizationSubject>,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(user) = selected else {
        return div().into_any_element();
    };
    let user_id = user.id;
    let status_action = if user.status == UserStatus::Active {
        "停用"
    } else {
        "启用"
    };

    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_title("账号操作"))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w_0().child(format!(
                    "{}（{}） · v{}",
                    user.display_name, user.login_name, user.version
                )))
                .child(
                    Button::new(SharedString::from(format!("users-status-{user_id}")))
                        .label(status_action)
                        .when(user.status == UserStatus::Active, |button| button.danger())
                        .compact()
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let target = if user.status == UserStatus::Active {
                                UserStatus::Disabled
                            } else {
                                UserStatus::Active
                            };
                            change_user_status(app, user_id, target, cx);
                        })),
                )
                .when(user.status == UserStatus::Active, |row| {
                    row.child(
                        Button::new(SharedString::from(format!("users-lock-{user_id}")))
                            .label("锁定")
                            .compact()
                            .on_click(cx.listener(move |app, _, _, cx| {
                                change_user_status(app, user_id, UserStatus::Locked, cx);
                            })),
                    )
                })
                .child(
                    Button::new(SharedString::from(format!("users-sessions-{user_id}")))
                        .label("会话")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(move |app, _, _, cx| {
                            load_sessions(app, user_id, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("users-audit-{user_id}")))
                        .label("审计")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(move |app, _, _, cx| {
                            load_audit(app, user_id, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("users-authorization-{user_id}")))
                        .label("数据范围与字段权限")
                        .when(
                            authorization_subject == Some(AuthorizationSubject::User(user_id)),
                            |button| button.primary(),
                        )
                        .when(
                            authorization_subject != Some(AuthorizationSubject::User(user_id)),
                            |button| button.ghost(),
                        )
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let label = app.workbench.as_ref().and_then(|wb| {
                                wb.users_form
                                    .users
                                    .iter()
                                    .find(|user| user.id == user_id)
                                    .map(|user| {
                                        format!("用户 {}（{}）", user.display_name, user.login_name)
                                    })
                            });
                            if let Some(label) = label {
                                load_authorization(
                                    app,
                                    AuthorizationSubject::User(user_id),
                                    label,
                                    window,
                                    cx,
                                );
                            }
                        })),
                ),
        )
        .child(role_line(
            "角色替换",
            roles,
            role_codes,
            "users-replace-role",
            cx,
        ))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.))
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("保存角色会撤销该用户现有会话"),
                )
                .child(
                    Button::new(SharedString::from(format!("users-roles-save-{user_id}")))
                        .label("保存角色")
                        .primary()
                        .compact()
                        .on_click(cx.listener(move |app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            let Some(current) = wb.users_form.selected_user.and_then(|id| {
                                wb.users_form
                                    .users
                                    .iter()
                                    .find(|user| user.id == id)
                                    .cloned()
                            }) else {
                                return;
                            };
                            let role_codes = available_role_codes(
                                &wb.users_form.role_codes,
                                &wb.users_form.roles,
                            );
                            if role_codes.is_empty() {
                                wb.set_error("请至少选择一个角色");
                                cx.notify();
                                return;
                            }
                            if role_codes == current.role_codes {
                                wb.set_notice("角色未变更");
                                cx.notify();
                                return;
                            }
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend
                                    .replace_managed_user_roles(
                                        current.id,
                                        role_codes,
                                        current.version,
                                    )
                                    .await
                            });
                            let updated = result.as_ref().ok().cloned();
                            if finish_and_reload(wb, "替换角色", result) {
                                if let Some(user) = updated {
                                    wb.users_form.role_codes = user.role_codes;
                                    wb.users_form.role_draft_dirty = false;
                                }
                                wb.users_form.sessions = None;
                                wb.users_form.audit = None;
                            }
                            cx.notify();
                        })),
                ),
        )
        .child(render_sessions(sessions.as_deref(), user_id, cx))
        .child(render_audit(audit.as_deref(), users))
        .into_any_element()
}

fn role_line(
    label: &'static str,
    roles: &[Role],
    selected: &[String],
    id_prefix: &'static str,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let toggle: fn(&mut UsersForm, String) = if id_prefix == "users-new-role" {
        toggle_new_role
    } else {
        toggle_replacement_role
    };
    let mut buttons = div()
        .flex()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap_1();
    for (index, role) in roles.iter().enumerate() {
        let code = role.role_code.clone();
        let active = selected.contains(&code);
        buttons = buttons.child(
            Button::new(SharedString::from(format!("{id_prefix}-{index}")))
                .label(format!("{} · {}", role.role_name, role.role_code))
                .compact()
                .when(active, |button| button.primary())
                .when(!active, |button| button.ghost())
                .on_click(cx.listener(move |app, _, _, cx| {
                    if let Some(wb) = app.workbench.as_mut() {
                        toggle(&mut wb.users_form, code.clone());
                    }
                    cx.notify();
                })),
        );
    }
    if roles.is_empty() {
        buttons = buttons.child(
            div()
                .text_size(px(12.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child("暂无角色"),
        );
    }
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_2()
        .child(
            div()
                .w(px(110.))
                .flex_shrink_0()
                .pt_0p5()
                .text_size(px(12.5))
                .text_right()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(buttons)
        .into_any_element()
}

fn render_sessions(
    sessions: Option<&[SessionInfo]>,
    user_id: Uuid,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(sessions) = sessions else {
        return div().into_any_element();
    };
    let mut table = div().flex().flex_col().child(table_row(
        vec![
            ("会话 ID".into(), Some(px(280.))),
            ("建立时间".into(), Some(px(190.))),
            ("到期时间".into(), Some(px(190.))),
            ("操作".into(), Some(px(64.))),
        ],
        true,
        None,
    ));
    for session in sessions {
        let session_id = session.id;
        table = table.child(table_row(
            vec![
                (session.id.to_string(), Some(px(280.))),
                (time_text(session.created_at), Some(px(190.))),
                (time_text(session.expires_at), Some(px(190.))),
            ],
            false,
            Some(
                Button::new(SharedString::from(format!("users-revoke-{session_id}")))
                    .label("撤销")
                    .danger()
                    .compact()
                    .on_click(cx.listener(move |app, _, _, cx| {
                        let Some(wb) = app.workbench.as_mut() else {
                            return;
                        };
                        if wb.users_form.selected_user != Some(user_id) {
                            return;
                        }
                        let backend = wb.backend.clone();
                        let result = wb.runtime.block_on(async move {
                            backend
                                .revoke_managed_user_session(user_id, session_id)
                                .await
                        });
                        finish_action(wb, "撤销会话", result.map(|_| ()), false);
                        if wb.error.is_none() {
                            if let Some(sessions) = wb.users_form.sessions.as_mut() {
                                sessions.retain(|session| session.id != session_id);
                            }
                            wb.users_form.audit = None;
                        }
                        cx.notify();
                    })),
            ),
        ));
    }
    if sessions.is_empty() {
        table = table.child(empty_row("无有效会话"));
    }
    div()
        .flex()
        .flex_col()
        .gap_1()
        .mt_1()
        .child(section_title("会话"))
        .child(table)
        .into_any_element()
}

fn render_audit(audit: Option<&[AuditEvent]>, users: &[ManagedUser]) -> AnyElement {
    let Some(audit) = audit else {
        return div().into_any_element();
    };
    let mut table = div().flex().flex_col().child(table_row(
        vec![
            ("动作".into(), Some(px(170.))),
            ("操作者".into(), Some(px(160.))),
            ("时间".into(), Some(px(190.))),
            ("详情".into(), None),
        ],
        true,
        None,
    ));
    for event in audit {
        let actor = event
            .actor_user_id
            .and_then(|id| users.iter().find(|user| user.id == id))
            .map(|user| format!("{}（{}）", user.display_name, user.login_name))
            .unwrap_or_else(|| {
                event
                    .actor_user_id
                    .map(|id| id.to_string())
                    .unwrap_or_else(|| "系统".to_string())
            });
        let detail = serde_json::to_string(&event.detail).unwrap_or_else(|_| "—".to_string());
        table = table.child(table_row(
            vec![
                (event.action.clone(), Some(px(170.))),
                (actor, Some(px(160.))),
                (time_text(event.occurred_at), Some(px(190.))),
                (detail, None),
            ],
            false,
            None,
        ));
    }
    if audit.is_empty() {
        table = table.child(empty_row("暂无审计"));
    }
    div()
        .flex()
        .flex_col()
        .gap_1()
        .mt_1()
        .child(section_title("审计"))
        .child(table)
        .into_any_element()
}

fn change_user_status(
    app: &mut CablePilotApp,
    user_id: Uuid,
    target: UserStatus,
    cx: &mut Context<CablePilotApp>,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    let Some(current) = wb
        .users_form
        .users
        .iter()
        .find(|user| user.id == user_id)
        .cloned()
    else {
        return;
    };
    let action = match target {
        UserStatus::Active => "启用用户",
        UserStatus::Locked => "锁定用户",
        UserStatus::Disabled => "停用用户",
    };
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        backend
            .set_managed_user_status(current.id, target, current.version)
            .await
    });
    if finish_and_reload(wb, action, result) {
        wb.users_form.sessions = None;
        wb.users_form.audit = None;
    }
    cx.notify();
}

fn report_authorization_draft(wb: &mut Workbench, action: &str, result: Result<(), AppError>) {
    match result {
        Ok(()) => wb.set_notice(format!("{action}已添加到草稿，保存后生效")),
        Err(error) => wb.set_error(format!("{action}失败：{error}")),
    }
}

fn require_authorization_admin(wb: &mut Workbench) -> bool {
    if wb.access.can(permission::ADMIN_MANAGE) {
        true
    } else {
        wb.set_error(format!("没有权限：{}", permission::ADMIN_MANAGE));
        false
    }
}

fn load_authorization(
    app: &mut CablePilotApp,
    subject: AuthorizationSubject,
    label: String,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if !require_authorization_admin(wb) {
        cx.notify();
        return;
    }
    if wb.backend.is_solo() {
        wb.set_error("用户/角色数据范围与字段权限仅在企业服务器模式支持");
        cx.notify();
        return;
    }
    let current = wb.users_form.authorization.subject;
    if current.is_some()
        && wb.users_form.authorization.dirty()
        && !(wb.users_form.authorization.conflict && current == Some(subject))
    {
        if wb.users_form.authorization.conflict {
            wb.set_error("授权版本冲突，请先刷新或关闭当前授权");
        } else {
            wb.set_error("当前授权有未保存修改，请先保存或关闭后再切换");
        }
        cx.notify();
        return;
    }
    let exists = match subject {
        AuthorizationSubject::User(id) => wb.users_form.users.iter().any(|user| user.id == id),
        AuthorizationSubject::Role(id) => wb.users_form.roles.iter().any(|role| role.id == id),
    };
    if !exists {
        wb.set_error("授权对象已不存在，请刷新用户列表");
        cx.notify();
        return;
    }

    let backend = wb.backend.clone();
    let catalog = match wb.users_form.authorization.catalog.clone() {
        Some(catalog) => Ok(catalog),
        None => wb
            .runtime
            .block_on(async move { backend.authorization_catalog().await }),
    };
    let catalog = match catalog {
        Ok(catalog) => catalog,
        Err(error) => {
            wb.set_error(format!("读取授权目录失败：{error}"));
            cx.notify();
            return;
        }
    };
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        match subject {
            AuthorizationSubject::User(id) => backend.managed_user_authorization(id).await,
            AuthorizationSubject::Role(id) => backend.managed_role_authorization(id).await,
        }
    });
    match result {
        Ok(settings) => {
            clear(&mut wb.users_form.authorization.scope_key, window, cx);
            clear(&mut wb.users_form.authorization.reason, window, cx);
            wb.users_form
                .authorization
                .open(subject, label, catalog, settings);
            wb.error = None;
            wb.notice = None;
        }
        Err(error) => wb.set_error(format!("读取授权失败：{error}")),
    }
    cx.notify();
}

fn save_authorization(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if !require_authorization_admin(wb) {
        cx.notify();
        return;
    }
    if wb.backend.is_solo() {
        wb.set_error("用户/角色数据范围与字段权限仅在企业服务器模式支持");
        cx.notify();
        return;
    }
    let Some(subject) = wb.users_form.authorization.subject else {
        return;
    };
    let reason = text_of(&wb.users_form.authorization.reason, cx);
    let input = match wb.users_form.authorization.prepare_save(&reason) {
        Ok(input) => input,
        Err(error) => {
            wb.set_error(format!("保存授权失败：{error}"));
            cx.notify();
            return;
        }
    };
    let backend = wb.backend.clone();
    let result = wb.runtime.block_on(async move {
        match subject {
            AuthorizationSubject::User(id) => {
                backend.replace_managed_user_authorization(id, input).await
            }
            AuthorizationSubject::Role(id) => {
                backend.replace_managed_role_authorization(id, input).await
            }
        }
    });
    match result {
        Ok(settings) => {
            wb.users_form.authorization.apply_loaded(settings);
            clear(&mut wb.users_form.authorization.reason, window, cx);
            wb.users_form.sessions = None;
            wb.users_form.audit = None;
            let mut refresh_errors = Vec::new();
            let backend = wb.backend.clone();
            let refreshed = wb.runtime.block_on(async move {
                match subject {
                    AuthorizationSubject::User(id) => backend.managed_user_authorization(id).await,
                    AuthorizationSubject::Role(id) => backend.managed_role_authorization(id).await,
                }
            });
            match refreshed {
                Ok(settings) => wb.users_form.authorization.apply_loaded(settings),
                Err(error) => refresh_errors.push(format!("刷新授权失败：{error}")),
            }
            if let Err(error) = reload_catalog(wb) {
                refresh_errors.push(format!("刷新用户/角色失败：{error}"));
            }
            if refresh_errors.is_empty() {
                wb.set_notice("授权已保存并刷新，旧会话已失效");
            } else {
                wb.set_error(format!(
                    "授权已保存，旧会话已失效；{}",
                    refresh_errors.join("；")
                ));
            }
        }
        Err(AppError::Conflict(_)) => {
            wb.users_form.authorization.mark_conflict();
            wb.set_error("授权版本冲突，请刷新后重新编辑；未自动重试");
        }
        Err(error) => wb.set_error(format!("保存授权失败：{error}")),
    }
    cx.notify();
}

fn reload_catalog(wb: &mut Workbench) -> Result<(), AppError> {
    let backend = wb.backend.clone();
    let (users, roles) = wb.runtime.block_on(async move {
        tokio::try_join!(backend.list_managed_users(), backend.list_roles())
    })?;
    wb.users_form.sync_catalog(users, roles);
    Ok(())
}

fn finish_and_reload<T>(wb: &mut Workbench, action: &str, result: Result<T, AppError>) -> bool {
    let succeeded = result.is_ok();
    finish_action(wb, action, result.map(|_| ()), true);
    if !succeeded || wb.error.is_some() {
        return false;
    }
    if let Err(error) = reload_catalog(wb) {
        wb.set_error(format!("{action}完成，但刷新用户失败：{error}"));
        return false;
    }
    true
}

fn load_sessions(app: &mut CablePilotApp, user_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if wb.users_form.selected_user != Some(user_id)
        || !wb.users_form.users.iter().any(|user| user.id == user_id)
    {
        return;
    }
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.list_managed_user_sessions(user_id).await });
    match result {
        Ok(sessions) => {
            wb.users_form.sessions = Some(sessions);
            wb.error = None;
            wb.notice = None;
        }
        Err(error) => wb.set_error(format!("读取会话失败：{error}")),
    }
    cx.notify();
}

fn load_audit(app: &mut CablePilotApp, user_id: Uuid, cx: &mut Context<CablePilotApp>) {
    let Some(wb) = app.workbench.as_mut() else {
        return;
    };
    if wb.users_form.selected_user != Some(user_id)
        || !wb.users_form.users.iter().any(|user| user.id == user_id)
    {
        return;
    }
    let backend = wb.backend.clone();
    let result = wb
        .runtime
        .block_on(async move { backend.managed_user_audit(user_id).await });
    match result {
        Ok(audit) => {
            wb.users_form.audit = Some(audit);
            wb.error = None;
            wb.notice = None;
        }
        Err(error) => wb.set_error(format!("读取审计失败：{error}")),
    }
    cx.notify();
}

fn toggle_new_role(form: &mut UsersForm, code: String) {
    toggle_role(&mut form.new_role_codes, code);
}

fn toggle_replacement_role(form: &mut UsersForm, code: String) {
    toggle_role(&mut form.role_codes, code);
    form.role_draft_dirty = true;
}

fn toggle_role(selected: &mut Vec<String>, code: String) {
    if selected.contains(&code) {
        selected.retain(|value| value != &code);
    } else {
        selected.push(code);
    }
}

fn available_role_codes(selected: &[String], roles: &[Role]) -> Vec<String> {
    roles
        .iter()
        .filter(|role| selected.contains(&role.role_code))
        .map(|role| role.role_code.clone())
        .collect()
}

fn status_text(status: UserStatus) -> &'static str {
    match status {
        UserStatus::Active => "启用",
        UserStatus::Locked => "锁定",
        UserStatus::Disabled => "停用",
    }
}

fn role_text(codes: &[String]) -> String {
    if codes.is_empty() {
        "—".to_string()
    } else {
        codes.join("、")
    }
}

fn time_text(time: time::OffsetDateTime) -> String {
    time.format(&Rfc3339).unwrap_or_else(|_| time.to_string())
}

fn table_row(
    cells: Vec<(String, Option<Pixels>)>,
    header: bool,
    action: Option<Button>,
) -> gpui::Div {
    let mut row = div()
        .flex()
        .flex_row()
        .bg(color(if header {
            theme::BACKGROUND
        } else {
            theme::SURFACE
        }))
        .when(header, |row| row.font_weight(FontWeight::BOLD));
    for (text, width) in cells {
        let cell = div()
            .px_2()
            .py_0p5()
            .border_b_1()
            .border_color(color(theme::BORDER))
            .text_size(px(12.5))
            .whitespace_normal()
            .when_some(width, |cell, width| cell.w(width).flex_shrink_0())
            .when(width.is_none(), |cell| cell.flex_1().min_w_0())
            .child(text);
        row = row.child(cell);
    }
    if let Some(action) = action {
        row = row.child(
            div()
                .w(px(64.))
                .flex_shrink_0()
                .px_1()
                .py_0p5()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .text_size(px(12.5))
                .child(action),
        );
    }
    row
}

fn empty_row(text: &'static str) -> AnyElement {
    div()
        .px_2()
        .py_1()
        .border_b_1()
        .border_color(color(theme::BORDER))
        .bg(color(theme::SURFACE))
        .text_size(px(12.5))
        .text_color(color(theme::TEXT_SECONDARY))
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded_editor() -> AuthorizationEditor {
        let mut editor = AuthorizationEditor::default();
        editor.apply_loaded(AuthorizationSettings {
            policy: AuthorizationPolicy::default(),
            version: 7,
        });
        editor
    }

    #[::core::prelude::v1::test]
    fn authorization_draft_add_delete_validation_and_version_are_consistent() {
        let mut editor = loaded_editor();
        let warehouse = new_id().to_string();
        editor
            .add_data_scope(
                "reel".into(),
                "tenant".into(),
                String::new(),
                AccessEffect::Allow,
            )
            .unwrap();
        editor
            .add_data_scope(
                "reel".into(),
                "warehouse".into(),
                warehouse.clone(),
                AccessEffect::Deny,
            )
            .unwrap();
        editor
            .add_field_permission("inventory.cost".into(), AccessEffect::Deny)
            .unwrap();
        assert!(editor.dirty());
        assert_eq!(
            editor.loaded.as_ref().unwrap().policy,
            AuthorizationPolicy::default()
        );
        assert_eq!(editor.draft_policy().data_scopes.len(), 2);
        assert_eq!(editor.draft_policy().field_permissions.len(), 1);

        assert!(editor
            .add_data_scope(
                "reel".into(),
                "warehouse".into(),
                String::new(),
                AccessEffect::Allow,
            )
            .is_err());
        assert!(editor
            .add_data_scope(
                "reel".into(),
                "tenant".into(),
                warehouse,
                AccessEffect::Deny,
            )
            .is_err());
        let other_warehouse = new_id().to_string();
        assert!(editor
            .add_data_scope(
                "reel".into(),
                "warehouse".into(),
                other_warehouse.clone(),
                AccessEffect::Allow,
            )
            .is_ok());
        assert!(editor
            .add_data_scope(
                "reel".into(),
                "warehouse".into(),
                other_warehouse,
                AccessEffect::Allow,
            )
            .is_err());
        assert!(editor
            .add_field_permission("inventory.cost".into(), AccessEffect::Allow)
            .is_err());
        assert!(editor
            .add_field_permission("unregistered".into(), AccessEffect::Allow)
            .is_err());

        editor.remove_data_scope(0);
        editor.remove_field_permission(0);
        assert_eq!(editor.draft_policy().data_scopes.len(), 2);
        assert!(editor.draft_policy().field_permissions.is_empty());
    }

    #[::core::prelude::v1::test]
    fn authorization_save_requires_reason_keeps_idempotency_key_and_refreshes_version() {
        let mut editor = loaded_editor();
        assert!(editor.prepare_save("   ").is_err());
        assert!(editor.prepare_save(&"x".repeat(501)).is_err());
        editor
            .add_data_scope(
                "sales_order".into(),
                "owner".into(),
                "*".into(),
                AccessEffect::Allow,
            )
            .unwrap();
        let first = editor
            .prepare_save("  允许销售负责人查看本人订单  ")
            .unwrap();
        assert_eq!(first.expected_version, 7);
        assert_eq!(first.reason, "允许销售负责人查看本人订单");
        assert!(!first.idempotency_key.is_empty());
        let replay = editor.prepare_save("允许销售负责人查看本人订单").unwrap();
        assert_eq!(first, replay);
        let changed = editor.prepare_save("调整后的变更原因").unwrap();
        assert_ne!(first.idempotency_key, changed.idempotency_key);

        editor.apply_loaded(AuthorizationSettings {
            policy: first.policy,
            version: 8,
        });
        assert!(!editor.dirty());
        assert!(editor.prepare_save("授权未变更").is_err());
    }

    #[::core::prelude::v1::test]
    fn authorization_conflict_blocks_save_until_explicit_refresh() {
        let mut editor = loaded_editor();
        editor
            .add_field_permission("partner.phone".into(), AccessEffect::Allow)
            .unwrap();
        editor.mark_conflict();
        assert!(editor.prepare_save("冲突后不得自动重试").is_err());
        assert!(editor.dirty());

        editor.apply_loaded(AuthorizationSettings {
            policy: AuthorizationPolicy::default(),
            version: 9,
        });
        assert!(!editor.conflict);
        assert!(!editor.dirty());
        editor
            .add_field_permission("partner.phone".into(), AccessEffect::Deny)
            .unwrap();
        let retry = editor.prepare_save("刷新后重新提交").unwrap();
        assert_eq!(retry.expected_version, 9);
    }

    #[::core::prelude::v1::test]
    fn role_toggle_is_reversible_and_does_not_duplicate() {
        let mut roles = Vec::new();
        toggle_role(&mut roles, "admin".to_string());
        assert_eq!(roles, ["admin"]);
        toggle_role(&mut roles, "admin".to_string());
        assert!(roles.is_empty());
        toggle_role(&mut roles, "admin".to_string());
        assert_eq!(roles, ["admin"]);
    }

    #[::core::prelude::v1::test]
    fn status_labels_cover_all_states() {
        assert_eq!(status_text(UserStatus::Active), "启用");
        assert_eq!(status_text(UserStatus::Locked), "锁定");
        assert_eq!(status_text(UserStatus::Disabled), "停用");
    }
}
