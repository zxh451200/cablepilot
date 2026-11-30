//! 系统设置：只读账套信息、连接维护、数据位置和使用方式切换。

use crate::app::{CablePilotApp, DataOperation, Page};
use crate::backup;
use crate::config::{self, LocalConfig, SoloOperator};
use crate::theme::{self, color};
use crate::views::reel_asset;
use crate::views::setup_wizard::state::WizardState;
use crate::workbench::{finish_action, section_title};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::AppError;
use gpui_kit::assets::IconName;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::*;

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let wb = app.workbench.as_ref().expect("工作台未初始化");
    let is_business = wb.mode_label.contains("服务器");
    let mode = if is_business { "Business" } else { "Solo" };
    let company = wb.company.name.clone();
    let data_location = if is_business {
        config::load()
            .and_then(|config| config.business)
            .map(|business| business.server_url)
            .filter(|url| !url.trim().is_empty())
            .unwrap_or_else(|| "未保存服务器地址".to_string())
    } else {
        config::database_path().display().to_string()
    };

    let reconnect = if is_business {
        action_row(
            "重新连接",
            "使用当前保存的服务器地址重新连接；连接失败时会显示配对页。",
            Button::new("settings-reconnect-business")
                .icon(IconName::RefreshCw)
                .label("重新连接服务器")
                .primary()
                .compact()
                .on_click(cx.listener(|app, _, _, cx| {
                    let server_config = config::load().and_then(|config| config.business);
                    app.open_business(server_config);
                    finish_reopen(app, "重新连接服务器");
                    cx.notify();
                })),
        )
    } else {
        action_row(
            "重新打开",
            "重新打开本机 SQLite 账套；不会删除现有数据。",
            Button::new("settings-reopen-solo")
                .icon(IconName::RefreshCw)
                .label("重新打开本机账套")
                .primary()
                .compact()
                .on_click(cx.listener(|app, _, _, cx| {
                    app.open_solo();
                    finish_reopen(app, "重新打开本机账套");
                    cx.notify();
                })),
        )
    };

    let update_section = crate::update::settings_section(app, window, cx);
    let license_section = license_section(app, is_business, cx);
    let operator_section = if is_business {
        div().into_any_element()
    } else {
        section("本机操作人", vec![operator_action(app, cx)]).into_any_element()
    };

    div()
        .id("system-settings")
        .w_full()
        .max_w(px(760.))
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .text_size(px(16.))
                        .font_weight(FontWeight::BOLD)
                        .child("系统设置"),
                )
                .child(
                    div()
                        .text_size(px(12.))
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("查看当前账套、维护连接或更改使用方式。"),
                ),
        )
        .child(section(
            "当前账套",
            vec![
                info_row("使用方式", format!("{mode}（{}）", wb.mode_label)),
                info_row("企业名称", company),
                info_row("数据位置", data_location),
                if is_business {
                    info_row("附件目录", "Business 附件由服务器保存".to_string())
                } else {
                    info_row("附件目录", config::attachments_path().display().to_string())
                },
            ],
        ))
        .child(section("连接维护", vec![reconnect]))
        .child(license_section)
        .child(update_section)
        .child(reel_asset_settings_section(app, cx))
        .child(mobile_section(app, is_business, cx))
        .child(operator_section)
        .child(section("数据与备份", data_actions(app, is_business, cx)))
        .child(diagnostics_section(app, is_business, cx))
        .child(section(
            "使用方式",
            vec![action_row(
                "修改使用方式",
                "返回首次启动向导并关闭当前工作台；不会删除数据库或配置。",
                Button::new("settings-change-mode")
                    .icon(IconName::ArrowLeftRight)
                    .label("修改使用方式")
                    .ghost()
                    .compact()
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.workbench = None;
                        app.pairing = None;
                        app.error = None;
                        app.wizard = WizardState::default();
                        app.page = Page::SetupWizard;
                        cx.notify();
                    })),
            )],
        ))
        .into_any_element()
}

fn license_section(
    app: &mut CablePilotApp,
    is_business: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    if !app.license_load_started {
        app.license_load_started = true;
        let runtime = app.runtime.clone();
        cx.spawn(async move |view, cx| {
            let status =
                cx.background_spawn(runtime.spawn(async move {
                    crate::license::load_at(time::OffsetDateTime::now_utc())
                }))
                .await
                .unwrap_or_default();
            let _ = view.update(cx, |app, cx| {
                app.license_status = status;
                app.license_loaded = true;
                cx.notify();
            });
        })
        .detach();
    }
    let edition = if is_business {
        cablepilot_core::domain::edition::Edition::Business
    } else {
        cablepilot_core::domain::edition::Edition::Solo
    };
    let status = app.license_status.clone();
    let status_text = if app.license_loaded {
        crate::license::status_text(&status, edition)
    } else {
        "正在读取本机许可…".to_string()
    };
    section(
        "版本与许可",
        vec![
            info_row("当前版本", status_text),
            info_row("许可文件", crate::license::path().display().to_string()),
            action_row(
                "导入许可",
                "导入本地 JSON 许可文件；不影响业务数据访问、备份和导出。高级功能仍须服务端校验。",
                Button::new("settings-import-license")
                    .icon(IconName::Upload)
                    .label("导入许可文件")
                    .ghost()
                    .compact()
                    .on_click(cx.listener(|app, _, _, cx| {
                        let Some(source) = rfd::FileDialog::new()
                            .add_filter("CablePilot 许可", &["json"])
                            .set_title("导入 CablePilot 许可文件")
                            .pick_file()
                        else {
                            return;
                        };
                        let runtime = app.runtime.clone();
                        app.license_load_started = true;
                        cx.spawn(async move |view, cx| {
                            let result = cx
                                .background_spawn(
                                    runtime.spawn(async move { crate::license::import(&source) }),
                                )
                                .await
                                .unwrap_or_else(|_| Err("许可导入任务异常退出".to_string()));
                            let _ = view.update(cx, |app, cx| {
                                match result {
                                    Ok(license) => {
                                        let message = format!(
                                            "已导入 {} 版本许可，接收方：{}",
                                            license.edition.label(),
                                            license.licensee
                                        );
                                        app.license_status = crate::license::LicenseStatus {
                                            license: Some(license),
                                            error: None,
                                        };
                                        app.license_loaded = true;
                                        if let Some(workbench) = app.workbench.as_mut() {
                                            workbench.set_notice(message);
                                        }
                                    }
                                    Err(error) => {
                                        if let Some(workbench) = app.workbench.as_mut() {
                                            workbench.set_error(error);
                                        }
                                    }
                                }
                                cx.notify();
                            });
                        })
                        .detach();
                    })),
            ),
        ],
    )
    .into_any_element()
}

fn reel_asset_settings_section(app: &CablePilotApp, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let wb = app.workbench.as_ref().expect("工作台未初始化");
    let enabled = wb.reel_asset_settings.reel_asset_lending;
    let can_admin = wb.access.can(permission::ADMIN_MANAGE);
    let can_view = wb.access.can(permission::INVENTORY_VIEW);
    let pending = wb.reel_asset_form.pending_settings.has_request();
    let row = if !can_view {
        note_row("当前账号没有库存查看权限，不能读取盘具借还开关。").into_any_element()
    } else {
        action_row(
            "盘具借还",
            "启用后显示盘具资产导航；借出收押金，归还退款，遗失或报废没收押金。默认关闭。",
            Button::new("settings-reel-asset-lending")
                .icon(if enabled {
                    IconName::Check
                } else {
                    IconName::RefreshCw
                })
                .label(if !can_admin {
                    "仅管理员可修改"
                } else if pending {
                    "重试保存开关"
                } else if enabled {
                    "关闭盘具借还"
                } else {
                    "开启盘具借还"
                })
                .ghost()
                .compact()
                .disabled(!can_admin)
                .on_click(cx.listener(|app, _, _, cx| {
                    reel_asset::toggle_settings_from_ui(app, cx);
                })),
        )
        .into_any_element()
    };
    section(
        "盘具借还与押金",
        vec![
            info_row(
                "当前开关",
                if enabled {
                    "已开启".to_string()
                } else {
                    "已关闭（默认）".to_string()
                },
            ),
            row,
        ],
    )
    .into_any_element()
}

fn mobile_section(
    app: &CablePilotApp,
    is_business: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    if !is_business {
        return note_row("手机入库仅在连接企业服务器时可用；本机账套不会对外开放端口。")
            .into_any_element();
    }
    let wb = app.workbench.as_ref().expect("工作台未初始化");
    if !wb
        .access
        .can(cablepilot_core::domain::identity::permission::INVENTORY_RECEIVE)
    {
        return note_row("当前账号没有入库权限，不能生成手机配对码。").into_any_element();
    }
    let pairing = wb.mobile_pairing.clone();
    let devices = wb.mobile_devices.clone();
    let busy = wb.mobile_busy;
    let mut rows = vec![action_row(
        "绑定手机",
        "生成 5 分钟有效的一次性配对码，用手机相机扫描二维码。互联网访问必须使用 HTTPS。",
        Button::new("settings-mobile-pair")
            .icon(IconName::Smartphone)
            .label(if busy {
                "正在处理…"
            } else {
                "生成配对二维码"
            })
            .primary()
            .compact()
            .disabled(busy)
            .on_click(cx.listener(|app, _, _, cx| {
                let wb = app.workbench.as_mut().expect("工作台未初始化");
                let backend = wb.backend.clone();
                let runtime = wb.runtime.clone();
                wb.mobile_busy = true;
                wb.mobile_pairing = None;
                cx.notify();
                cx.spawn(async move |view, cx| {
                    let result = cx
                        .background_spawn(
                            runtime.spawn(async move { backend.create_mobile_pairing().await }),
                        )
                        .await
                        .unwrap_or_else(|error| {
                            Err(AppError::Storage(format!(
                                "生成手机配对码任务异常：{error}"
                            )))
                        });
                    let _ = view.update(cx, |app, cx| {
                        let wb = app.workbench.as_mut().expect("工作台未初始化");
                        wb.mobile_busy = false;
                        match result {
                            Ok(pairing) => {
                                wb.mobile_pairing = Some(pairing);
                                wb.set_notice("手机配对码已生成，请在 5 分钟内完成绑定");
                            }
                            Err(error) => wb.set_error(format!("生成手机配对码失败：{error}")),
                        }
                        cx.notify();
                    });
                })
                .detach();
            })),
    )];
    if let Some(pairing) =
        pairing.filter(|pairing| pairing.expires_at > time::OffsetDateTime::now_utc())
    {
        let url = config::load()
            .and_then(|config| config.business)
            .map(|business| {
                format!(
                    "{}{}",
                    business.server_url.trim_end_matches('/'),
                    pairing.mobile_path
                )
            })
            .unwrap_or_else(|| pairing.mobile_path.clone());
        let qr = qrcode::QrCode::new(url.as_bytes())
            .map(|code| {
                code.render::<qrcode::render::unicode::Dense1x2>()
                    .quiet_zone(true)
                    .module_dimensions(1, 1)
                    .build()
            })
            .unwrap_or_else(|_| pairing.code.clone());
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_4()
                .p_3()
                .mt_2()
                .rounded_sm()
                .bg(color(theme::SURFACE))
                .border_1()
                .border_color(color(theme::BORDER))
                .child(
                    div().p_2().bg(gpui::rgb(0xffffff)).child(
                        div()
                            .font_family("monospace")
                            .text_size(px(9.))
                            .line_height(px(9.))
                            .text_color(gpui::rgb(0x000000))
                            .whitespace_nowrap()
                            .child(qr),
                    ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child("配对码"),
                        )
                        .child(
                            div()
                                .text_size(px(22.))
                                .font_weight(FontWeight::BOLD)
                                .child(pairing.code),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(color(theme::TEXT_SECONDARY))
                                .child(format!(
                                    "有效期至 {}",
                                    pairing
                                        .expires_at
                                        .format(&time::format_description::well_known::Rfc3339)
                                        .unwrap_or_default()
                                )),
                        ),
                )
                .into_any_element(),
        );
    }
    rows.push(action_row(
        "刷新设备",
        "只显示当前账号已绑定且未过期的手机。",
        Button::new("settings-mobile-devices")
            .icon(IconName::RefreshCw)
            .label("刷新已绑手机")
            .ghost()
            .compact()
            .disabled(busy)
            .on_click(cx.listener(|app, _, _, cx| {
                let wb = app.workbench.as_mut().expect("工作台未初始化");
                let backend = wb.backend.clone();
                let runtime = wb.runtime.clone();
                wb.mobile_busy = true;
                cx.notify();
                cx.spawn(async move |view, cx| {
                    let result = cx
                        .background_spawn(
                            runtime.spawn(async move { backend.list_mobile_devices().await }),
                        )
                        .await
                        .unwrap_or_else(|error| {
                            Err(AppError::Storage(format!("读取已绑手机任务异常：{error}")))
                        });
                    let _ = view.update(cx, |app, cx| {
                        let wb = app.workbench.as_mut().expect("工作台未初始化");
                        wb.mobile_busy = false;
                        match result {
                            Ok(devices) => wb.mobile_devices = devices,
                            Err(error) => wb.set_error(format!("读取已绑手机失败：{error}")),
                        }
                        cx.notify();
                    });
                })
                .detach();
            })),
    ));
    for device in devices {
        let session_id = device.id;
        rows.push(action_row(
            "已绑手机",
            format!(
                "{} · 有效期至 {}",
                device.device_name.as_deref().unwrap_or("未命名手机"),
                device.expires_at.date()
            ),
            Button::new(format!("settings-mobile-revoke-{session_id}"))
                .label("移除")
                .ghost()
                .compact()
                .disabled(busy)
                .on_click(cx.listener(move |app, _, _, cx| {
                    let wb = app.workbench.as_mut().expect("工作台未初始化");
                    let backend = wb.backend.clone();
                    let runtime = wb.runtime.clone();
                    wb.mobile_busy = true;
                    cx.notify();
                    cx.spawn(async move |view, cx| {
                        let result = cx
                            .background_spawn(runtime.spawn(async move {
                                backend.revoke_mobile_device(session_id).await
                            }))
                            .await
                            .unwrap_or_else(|error| {
                                Err(AppError::Storage(format!("移除手机任务异常：{error}")))
                            });
                        let _ = view.update(cx, |app, cx| {
                            let wb = app.workbench.as_mut().expect("工作台未初始化");
                            wb.mobile_busy = false;
                            match result {
                                Ok(_) => {
                                    wb.mobile_devices.retain(|device| device.id != session_id);
                                    wb.set_notice("手机设备已移除，原手机需要重新绑定");
                                }
                                Err(error) => wb.set_error(format!("移除手机失败：{error}")),
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                })),
        ));
    }
    section("手机入库", rows).into_any_element()
}

fn operator_action(app: &CablePilotApp, cx: &mut Context<CablePilotApp>) -> AnyElement {
    let current = config::current_solo_operator();
    let next = match current {
        SoloOperator::Operator => SoloOperator::Reviewer,
        SoloOperator::Reviewer => SoloOperator::Operator,
    };
    let quality_pending = app
        .workbench
        .as_ref()
        .is_some_and(|workbench| workbench.quality_form.has_pending_write());
    action_row(
        current.display_name(),
        "审批人与提交人必须不同；切换后会重新打开账套，请先处理未知结果。",
        Button::new("settings-solo-operator")
            .icon(IconName::ArrowLeftRight)
            .label(format!("切换到{}", next.display_name()))
            .ghost()
            .compact()
            .disabled(quality_pending)
            .on_click(cx.listener(move |app, _, _, cx| {
                if let Some(workbench) = app.workbench.as_mut() {
                    if workbench.quality_form.has_pending_write() {
                        workbench.set_error("请先处理未知结果的质量审批");
                        cx.notify();
                        return;
                    }
                }
                if let Err(error) = config::set_solo_operator(next) {
                    if let Some(workbench) = app.workbench.as_mut() {
                        workbench.set_error(format!("切换本机操作人失败：{error}"));
                    }
                    cx.notify();
                    return;
                }
                app.open_solo();
                finish_reopen(app, &format!("已切换为{}", next.display_name()));
                cx.notify();
            })),
    )
}

/// 只有确实回到工作台且刷新没有报错时才显示成功提示。
fn finish_reopen(app: &mut CablePilotApp, action: &str) {
    if !matches!(app.page, Page::Workbench) || app.error.is_some() {
        return;
    }
    if let Some(wb) = app.workbench.as_mut() {
        if wb.error.is_none() {
            finish_action(wb, action, Ok(()), false);
        }
    }
}

fn data_actions(
    app: &CablePilotApp,
    is_business: bool,
    cx: &mut Context<CablePilotApp>,
) -> Vec<AnyElement> {
    if is_business {
        return vec![
            info_row("本地数据目录", config::data_dir().display().to_string()),
            note_row(
                "Business 账套由服务器管理员备份和恢复 PostgreSQL；本机客户端不保存业务数据库。",
            ),
        ];
    }
    let auto_backup = config::auto_backup_config();
    let backup_dir = auto_backup.directory.clone();
    let busy = app.data_operation != DataOperation::Idle;
    let retention = if auto_backup.retention == 0 {
        config::DEFAULT_BACKUP_RETENTION
    } else {
        auto_backup.retention
    };
    let mut rows = vec![
        info_row("本地数据目录", config::data_dir().display().to_string()),
        info_row(
            "自动备份",
            if auto_backup.enabled {
                format!("已开启 · 每日 · 保留最近 {retention} 份")
            } else {
                "已关闭".to_string()
            },
        ),
        info_row("备份目录", backup_dir.display().to_string()),
        info_row("附件目录", config::attachments_path().display().to_string()),
        info_row("最近自动备份", app.auto_backup.last_success_text()),
        note_row(
            "自动备份保留 .db 命名，同时生成同名 .attachments 伴随目录；SQLite 与附件对象全部成功才算备份完成。手动备份为包含数据库和附件的 .cablepilotbak ZIP。",
        ),
    ];
    if busy {
        rows.push(info_row(
            "后台任务",
            match app.data_operation {
                DataOperation::BackingUp => "正在备份 SQLite 和附件对象，请稍候…".to_string(),
                DataOperation::Restoring => "正在解压并校验备份，请稍候…".to_string(),
                DataOperation::Idle => String::new(),
            },
        ));
    }
    if let Some(error) = &app.auto_backup.error {
        rows.push(warning_row("自动备份异常", error.clone()));
    }
    rows.push(action_row(
        "自动备份开关",
        "开启后立即检查是否到期，之后每 24 小时检查；仅 Solo 运行，失败不会阻断工作台。",
        Button::new("settings-auto-backup-solo")
            .icon(if auto_backup.enabled {
                IconName::Check
            } else {
                IconName::RefreshCw
            })
            .label(if auto_backup.enabled {
                "关闭自动备份"
            } else {
                "开启自动备份"
            })
            .ghost()
            .compact()
            .disabled(busy)
            .on_click(cx.listener(move |app, _, _, cx| {
                let enabled = !config::auto_backup_config().enabled;
                if let Err(error) = config::set_auto_backup_enabled(enabled) {
                    if let Some(workbench) = app.workbench.as_mut() {
                        workbench.set_error(format!("保存自动备份设置失败：{error}"));
                    }
                    cx.notify();
                    return;
                }
                app.auto_backup.error = None;
                if enabled {
                    app.request_auto_backup_check();
                }
                if let Some(workbench) = app.workbench.as_mut() {
                    workbench.set_notice(if enabled {
                        "自动备份已开启"
                    } else {
                        "自动备份已关闭"
                    });
                }
                cx.notify();
            })),
    ));
    rows.push(action_row(
        "备份账套",
        "在后台将 SQLite 与附件对象压缩为另存的 .cablepilotbak ZIP；不会覆盖已有文件。",
        Button::new("settings-backup-solo")
            .icon(IconName::Download)
            .label("备份账套")
            .compact()
            .disabled(busy)
            .on_click(cx.listener(move |app, _, _, cx| {
                if app.data_operation != DataOperation::Idle {
                    return;
                }
                let Some(target) = rfd::FileDialog::new()
                    .set_directory(&backup_dir)
                    .add_filter("CablePilot 备份", &["cablepilotbak"])
                    .set_file_name("cablepilot-backup.cablepilotbak")
                    .save_file()
                else {
                    return;
                };
                let source = config::database_path();
                app.data_operation = DataOperation::BackingUp;
                cx.notify();
                cx.spawn(async move |view, cx| {
                    let result = cx
                        .background_spawn(backup::create_manual_backup(source, target.clone()))
                        .await;
                    let _ = view.update(cx, |app, cx| {
                        app.data_operation = DataOperation::Idle;
                        match result {
                            Ok(()) => {
                                if let Some(workbench) = app.workbench.as_mut() {
                                    workbench.set_notice(format!("备份完成：{}", target.display()));
                                }
                            }
                            Err(error) => {
                                if let Some(workbench) = app.workbench.as_mut() {
                                    workbench.set_error(format!("备份失败：{error}"));
                                }
                            }
                        }
                        cx.notify();
                    });
                })
                .detach();
            })),
    ));
    rows.push(action_row(
        "恢复账套",
        "后台校验新 ZIP 或旧 DB，另存为新数据库及 .attachments 目录；不会覆盖已有账套。",
        Button::new("settings-restore-solo")
            .icon(IconName::Upload)
            .label("恢复账套")
            .ghost()
            .compact()
            .disabled(busy)
            .on_click(cx.listener(move |app, _, _, cx| {
                if app.data_operation != DataOperation::Idle {
                    return;
                }
                let Some(source) = rfd::FileDialog::new()
                    .add_filter("CablePilot 备份", &["cablepilotbak", "db"])
                    .pick_file()
                else {
                    return;
                };
                let restored_dir = config::data_dir().join("restored");
                if let Err(error) = std::fs::create_dir_all(&restored_dir) {
                    if let Some(workbench) = app.workbench.as_mut() {
                        workbench.set_error(format!("创建恢复目录失败：{error}"));
                    }
                    cx.notify();
                    return;
                }
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs())
                    .unwrap_or_default();
                let Some(target) = rfd::FileDialog::new()
                    .set_directory(&restored_dir)
                    .add_filter("SQLite 数据库", &["db"])
                    .set_file_name(format!("cablepilot-restored-{timestamp}.db"))
                    .save_file()
                else {
                    return;
                };
                let previous_config = config::load();
                app.data_operation = DataOperation::Restoring;
                cx.notify();
                cx.spawn(async move |view, cx| {
                    let result = cx
                        .background_spawn(backup::restore_backup(source, target.clone()))
                        .await;
                    let _ = view.update(cx, |app, cx| {
                        app.data_operation = DataOperation::Idle;
                        let report = match result {
                            Ok(report) => report,
                            Err(error) => {
                                if let Some(workbench) = app.workbench.as_mut() {
                                    workbench.set_error(format!("恢复失败：{error}"));
                                }
                                cx.notify();
                                return;
                            }
                        };
                        let restored_config = LocalConfig {
                            mode: cablepilot_core::domain::deployment::DeploymentMode::Solo,
                            business: None,
                            solo_database: Some(target.clone()),
                            solo_operator: config::current_solo_operator(),
                        };
                        if let Err(error) = config::save(&restored_config) {
                            let cleanup = backup::cleanup_restored_pair(&target)
                                .err()
                                .map(|error| format!("；清理恢复文件失败：{error}"))
                                .unwrap_or_default();
                            if let Some(workbench) = app.workbench.as_mut() {
                                workbench
                                    .set_error(format!("保存恢复账套位置失败：{error}{cleanup}"));
                            }
                            cx.notify();
                            return;
                        }

                        let previous_workbench = app.workbench.take();
                        app.open_solo();
                        if let Some(error) = app.error.take() {
                            let mut message = format!("恢复文件已校验，但打开账套失败：{error}");
                            if let Some(previous) = previous_config {
                                match config::save(&previous) {
                                    Ok(()) => {
                                        if let Err(cleanup_error) =
                                            backup::cleanup_restored_pair(&target)
                                        {
                                            message.push_str(&format!(
                                                "；清理恢复文件失败：{cleanup_error}"
                                            ));
                                        }
                                    }
                                    Err(rollback_error) => {
                                        message.push_str(&format!(
                                            "；恢复原配置失败：{rollback_error}，已保留完整恢复文件"
                                        ));
                                    }
                                }
                            }
                            app.workbench = previous_workbench;
                            app.page = Page::Workbench;
                            if let Some(workbench) = app.workbench.as_mut() {
                                workbench.set_error(message);
                            } else {
                                app.error = Some(message.into());
                            }
                            cx.notify();
                            return;
                        }

                        if let Some(workbench) = app.workbench.as_mut() {
                            let warning = report.warning.unwrap_or_default();
                            let notice = if warning.is_empty() {
                                format!(
                                    "恢复完成：{}；{} 个附件",
                                    target.display(),
                                    report.attachment_count
                                )
                            } else {
                                format!(
                                    "恢复完成：{}；{} 个附件；{warning}",
                                    target.display(),
                                    report.attachment_count,
                                )
                            };
                            workbench.set_notice(notice);
                        }
                        cx.notify();
                    });
                })
                .detach();
            })),
    ));
    rows
}

fn diagnostics_section(
    app: &CablePilotApp,
    is_business: bool,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let busy = app.diagnostics_busy || app.data_operation != DataOperation::Idle;
    section(
        "诊断",
        vec![action_row(
            "本机诊断",
            "选择保存位置后，在本机生成仅含系统元数据的 ZIP；不会上传。",
            Button::new("settings-export-diagnostics")
                .icon(IconName::Download)
                .label(if busy {
                    "正在生成…"
                } else {
                    "导出诊断"
                })
                .compact()
                .disabled(busy)
                .on_click(cx.listener(move |app, _, _, cx| {
                    if app.diagnostics_busy || app.data_operation != DataOperation::Idle {
                        return;
                    }
                    // 必须先由用户通过原生另存为对话框明确选择输出路径。
                    let Some(target) = rfd::FileDialog::new()
                        .add_filter("CablePilot 诊断", &["zip"])
                        .set_file_name("cablepilot-diagnostics.zip")
                        .set_title("保存 CablePilot 本机诊断")
                        .save_file()
                    else {
                        return;
                    };
                    let mode = if is_business {
                        cablepilot_core::domain::deployment::DeploymentMode::Business
                    } else {
                        cablepilot_core::domain::deployment::DeploymentMode::Solo
                    };
                    let runtime = app
                        .workbench
                        .as_ref()
                        .expect("工作台未初始化")
                        .runtime
                        .clone();
                    app.diagnostics_busy = true;
                    cx.notify();
                    cx.spawn(async move |view, cx| {
                        let result = cx
                            .background_spawn(runtime.spawn(async move {
                                let license =
                                    crate::license::load_at(time::OffsetDateTime::now_utc());
                                crate::diagnostics::export(target.clone(), mode, license).await
                            }))
                            .await
                            .unwrap_or_else(|_| Err("诊断导出任务异常退出".to_string()));
                        let _ = view.update(cx, |app, cx| {
                            app.diagnostics_busy = false;
                            match result {
                                Ok(()) => {
                                    if let Some(workbench) = app.workbench.as_mut() {
                                        workbench.set_notice(format!(
                                            "诊断已保存：{}",
                                            target.display()
                                        ));
                                    }
                                }
                                Err(error) => {
                                    if let Some(workbench) = app.workbench.as_mut() {
                                        workbench.set_error(format!("导出诊断失败：{error}"));
                                    }
                                }
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                })),
        )],
    )
    .into_any_element()
}

fn section(title: &'static str, rows: Vec<AnyElement>) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(section_title(title))
        .children(rows)
}

fn info_row(label: &'static str, value: String) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_3()
        .py_1()
        .child(
            div()
                .w(px(116.))
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(13.))
                .line_height(relative(1.45))
                .whitespace_normal()
                .child(value),
        )
        .into_any_element()
}

fn warning_row(label: &'static str, value: String) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_3()
        .py_1()
        .child(
            div()
                .w(px(116.))
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_color(color(theme::WARNING))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.5))
                .line_height(relative(1.45))
                .whitespace_normal()
                .text_color(color(theme::WARNING))
                .child(value),
        )
        .into_any_element()
}

fn action_row(label: &'static str, description: impl Into<String>, button: Button) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap_3()
        .py_1()
        .child(
            div()
                .w(px(116.))
                .flex_shrink_0()
                .text_size(px(12.5))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.5))
                .line_height(relative(1.45))
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(description.into()),
        )
        .child(div().flex_shrink_0().child(button))
        .into_any_element()
}

fn note_row(text: &'static str) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap_3()
        .py_1()
        .child(div().w(px(116.)).flex_shrink_0())
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(12.))
                .line_height(relative(1.5))
                .whitespace_normal()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(text),
        )
        .into_any_element()
}
