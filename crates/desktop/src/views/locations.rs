//! 货架、父子库位与同仓盘号移库：紧凑的分栏桌面页面。
//!
//! 写请求保留完整快照和幂等键；权限由导航、按钮和后端共同门控。

use crate::app::CablePilotApp;
use crate::backend::{
    CreateReelLocationMoveInput, CreateWarehouseLocationInput, CreateWarehouseRackInput,
    CreateWarehouseZoneInput, PendingWrite, PostReelLocationMoveInput, SetWarehouseZoneStatusInput,
    UpdateWarehouseZoneInput,
};
use crate::theme::{self, color};
use crate::workbench::{
    clear, field, finish_action, picker_row, section_title, text_of, Workbench,
};
use cablepilot_core::domain::identity::permission;
use cablepilot_core::domain::ids::ReelId;
use cablepilot_core::domain::location::{
    ReelLocationMove, ReelLocationMoveStatus, WarehouseLocation, WarehouseRack, WarehouseZone,
    WarehouseZoneId, WarehouseZoneType,
};
use cablepilot_core::domain::reel::{CableReel, QualityStatus, ReelStatus};
use cablepilot_core::services::location::ReelLocationMoveResult;
use gpui_kit::base::Disableable;
use gpui_kit::component::button::*;
use gpui_kit::component::input::InputState;
use gpui_kit::*;
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

#[derive(Default)]
pub struct LocationsForm {
    pub warehouse_id: Option<Uuid>,
    pub selected_zone: Option<WarehouseZoneId>,
    pub selected_rack: Option<Uuid>,
    pub selected_parent: Option<Uuid>,
    pub selected_reel: Option<ReelId>,
    pub selected_to_location: Option<Uuid>,
    pub selected_move: Option<Uuid>,
    zone_code: Option<Entity<InputState>>,
    zone_name: Option<Entity<InputState>>,
    new_zone_type: Option<WarehouseZoneType>,
    rack_code: Option<Entity<InputState>>,
    rack_name: Option<Entity<InputState>>,
    location_code: Option<Entity<InputState>>,
    location_name: Option<Entity<InputState>>,
    location_type: Option<Entity<InputState>>,
    picking_sequence: Option<Entity<InputState>>,
    document_no: Option<Entity<InputState>>,
    reason: Option<Entity<InputState>>,
    pending_zone: PendingWrite<CreateWarehouseZoneInput>,
    pending_zone_update: PendingWrite<UpdateWarehouseZoneInput>,
    pending_zone_status: PendingWrite<SetWarehouseZoneStatusInput>,
    pending_rack: PendingWrite<CreateWarehouseRackInput>,
    pending_location: PendingWrite<CreateWarehouseLocationInput>,
    pending_move: PendingWrite<CreateReelLocationMoveInput>,
    pending_post: PendingWrite<PostReelLocationMoveInput>,
    pub last_result: Option<ReelLocationMoveResult>,
}

impl LocationsForm {
    pub fn ensure(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.zone_code.is_none() {
            self.zone_code =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("区域编码，如 Z-01")));
        }
        if self.zone_name.is_none() {
            self.zone_name =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("区域名称，如 暂存区")));
        }
        if self.rack_code.is_none() {
            self.rack_code =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("货架编码，如 A")));
        }
        if self.rack_name.is_none() {
            self.rack_name =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("货架名称，如 电缆区")));
        }
        if self.location_code.is_none() {
            self.location_code =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("库位编码，如 A-01")));
        }
        if self.location_name.is_none() {
            self.location_name =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("库位名称，如 一层货位")));
        }
        if self.location_type.is_none() {
            self.location_type =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("类型，默认 storage")));
        }
        if self.picking_sequence.is_none() {
            self.picking_sequence =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("拣货顺序，默认 100")));
        }
        if self.document_no.is_none() {
            self.document_no = Some(
                cx.new(|cx| InputState::new(window, cx).placeholder("移库单号，如 LM-2026-001")),
            );
        }
        if self.reason.is_none() {
            self.reason =
                Some(cx.new(|cx| InputState::new(window, cx).placeholder("必填移库原因")));
        }
    }
}

fn location_depth(location: WarehouseLocation, locations: &[WarehouseLocation]) -> usize {
    let mut depth = 0;
    let mut current = location;
    let mut visited = HashSet::new();
    while let Some(parent_id) = current.parent_id {
        if !visited.insert(parent_id) {
            break;
        }
        let Some(parent) = locations.iter().find(|item| item.id == parent_id) else {
            break;
        };
        depth += 1;
        current = parent.clone();
    }
    depth
}

fn location_sort_path(
    location: &WarehouseLocation,
    locations: &[WarehouseLocation],
) -> Vec<(i32, String)> {
    let mut path = Vec::new();
    let mut current = location.clone();
    let mut visited = HashSet::new();
    loop {
        if !visited.insert(current.id) {
            break;
        }
        path.push((current.picking_sequence, current.code.clone()));
        let Some(parent_id) = current.parent_id else {
            break;
        };
        let Some(parent) = locations.iter().find(|item| item.id == parent_id) else {
            break;
        };
        current = parent.clone();
    }
    path.reverse();
    path
}

fn sorted_locations(locations: &[WarehouseLocation]) -> Vec<WarehouseLocation> {
    let paths: HashMap<_, _> = locations
        .iter()
        .map(|location| (location.id, location_sort_path(location, locations)))
        .collect();
    let mut result = locations.to_vec();
    result.sort_by(|left, right| {
        left.rack_id
            .cmp(&right.rack_id)
            .then_with(|| paths[&left.id].cmp(&paths[&right.id]))
    });
    result
}

fn can_adjust(wb: &Workbench) -> bool {
    wb.access.can(permission::INVENTORY_ADJUST)
}

fn zone_type_label(zone_type: WarehouseZoneType) -> &'static str {
    match zone_type {
        WarehouseZoneType::Normal => "正常区",
        WarehouseZoneType::Staging => "暂存区",
        WarehouseZoneType::Quarantine => "待检区",
        WarehouseZoneType::Returns => "退货区",
        WarehouseZoneType::InTransit => "在途区",
    }
}

fn location_is_selectable(
    wb: &Workbench,
    location: &WarehouseLocation,
    warehouse_id: Uuid,
) -> bool {
    if !location.is_active || location.warehouse_id != warehouse_id {
        return false;
    }
    let Some(rack) = wb
        .warehouse_racks
        .iter()
        .find(|rack| rack.id == location.rack_id)
    else {
        return false;
    };
    if !rack.is_active || rack.zone_id != location.zone_id {
        return false;
    }
    match location.zone_id {
        Some(zone_id) => wb.warehouse_zones.iter().any(|tree| {
            tree.zone.id == zone_id && tree.zone.warehouse_id == warehouse_id && tree.zone.is_active
        }),
        None => true,
    }
}

fn selected_reel<'a>(wb: &'a Workbench, reels: &'a [CableReel]) -> Option<&'a CableReel> {
    wb.locations_form
        .selected_reel
        .and_then(|id| reels.iter().find(|reel| reel.id == id))
}

fn movable_reel(reel: &CableReel, warehouse_id: Uuid) -> bool {
    reel.warehouse_id == warehouse_id
        && reel.location_id.is_some()
        && reel.quality_status == QualityStatus::Released
        && reel.status == ReelStatus::Available
        && !reel.remaining_length.is_zero()
        && reel.reserved_length.is_zero()
}

fn build_move_input(
    wb: &mut Workbench,
    cx: &mut Context<CablePilotApp>,
) -> Result<CreateReelLocationMoveInput, String> {
    let warehouse_id = wb
        .locations_form
        .warehouse_id
        .ok_or_else(|| "请先选择仓库".to_string())?;
    let selected_id = wb.locations_form.selected_reel;
    let reel = wb
        .reels
        .iter()
        .find(|reel| Some(reel.id) == selected_id)
        .cloned();
    let reel = reel.ok_or_else(|| "请先选择盘号".to_string())?;
    if !movable_reel(&reel, warehouse_id) {
        return Err("仅已放行、可用、无预留且有剩余长度的盘号可同仓移库".into());
    }
    let from = reel.location_id.unwrap();
    let to = wb
        .locations_form
        .selected_to_location
        .ok_or_else(|| "请选择目的库位".to_string())?;
    if from == to {
        return Err("来源库位与目的库位不能相同".into());
    }
    let Some(valid_to) = wb
        .warehouse_locations
        .iter()
        .find(|location| location.id == to)
        .cloned()
    else {
        return Err("目的库位不在当前仓库、已停用或与来源相同".into());
    };
    if !location_is_selectable(wb, &valid_to, warehouse_id) {
        return Err("目的库位不在当前仓库、已停用或与来源相同".into());
    }
    let document_no = text_of(&wb.locations_form.document_no, cx);
    let reason = text_of(&wb.locations_form.reason, cx);
    if document_no.trim().is_empty() || reason.trim().is_empty() {
        return Err("移库单号和原因不能为空".into());
    }
    Ok(CreateReelLocationMoveInput {
        warehouse_id,
        document_no: document_no.trim().into(),
        reel_id: reel.id,
        from_location_id: from,
        to_location_id: to,
        reason: reason.trim().into(),
        idempotency_key: String::new(),
    })
}

pub fn render(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let Some(wb) = app.workbench.as_mut() else {
        return div().into_any_element();
    };
    wb.locations_form.ensure(window, cx);
    if wb.locations_form.warehouse_id.is_none() {
        wb.locations_form.warehouse_id = Some(wb.warehouse.id);
    }
    let warehouse_id = wb.locations_form.warehouse_id.unwrap();
    let zones = wb
        .warehouse_zones
        .iter()
        .filter(|tree| tree.zone.warehouse_id == warehouse_id)
        .map(|tree| tree.zone.clone())
        .collect::<Vec<_>>();
    if wb
        .locations_form
        .selected_zone
        .is_some_and(|id| !zones.iter().any(|zone| zone.id == id))
    {
        wb.locations_form.selected_zone = None;
        wb.locations_form.selected_rack = None;
        wb.locations_form.selected_parent = None;
    }
    let racks = wb
        .warehouse_racks
        .iter()
        .filter(|rack| rack.warehouse_id == warehouse_id)
        .cloned()
        .collect::<Vec<_>>();
    let locations = wb
        .warehouse_locations
        .iter()
        .filter(|location| location.warehouse_id == warehouse_id)
        .cloned()
        .collect::<Vec<_>>();
    let reels = wb
        .reels
        .iter()
        .filter(|reel| reel.warehouse_id == warehouse_id)
        .cloned()
        .collect::<Vec<_>>();
    let moves = wb
        .reel_location_moves
        .iter()
        .filter(|movement| movement.warehouse_id == warehouse_id)
        .cloned()
        .collect::<Vec<_>>();
    if wb
        .locations_form
        .selected_rack
        .is_some_and(|id| !racks.iter().any(|rack| rack.id == id))
    {
        wb.locations_form.selected_rack = None;
        wb.locations_form.selected_parent = None;
    }
    if wb
        .locations_form
        .selected_reel
        .is_some_and(|id| !reels.iter().any(|reel| reel.id == id))
    {
        wb.locations_form.selected_reel = None;
        wb.locations_form.selected_to_location = None;
    }
    if wb
        .locations_form
        .selected_move
        .is_some_and(|id| !moves.iter().any(|movement| movement.id == id))
    {
        wb.locations_form.selected_move = None;
    }

    div()
        .id("warehouse-locations")
        .w_full()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .text_size(px(13.))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .child(
                    div()
                        .flex_1()
                        .child(section_title("仓库区域 / 货架 / 库位 / 同仓移库")),
                )
                .child(
                    Button::new("locations-refresh")
                        .label("刷新")
                        .icon(gpui_kit::assets::IconName::RefreshCw)
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|app, _, _, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.refresh();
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
                        .text_right()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("当前仓库"),
                )
                .children(wb.warehouses.iter().map(|warehouse| {
                    let id = warehouse.id;
                    picker_row(
                        format!("locations-warehouse-{id}"),
                        format!("{} · {}", warehouse.code, warehouse.name),
                        String::new(),
                        warehouse_id == id,
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if wb.locations_form.warehouse_id != Some(id) {
                                wb.locations_form.warehouse_id = Some(id);
                                wb.locations_form.selected_zone = None;
                                wb.locations_form.selected_rack = None;
                                wb.locations_form.selected_parent = None;
                                wb.locations_form.selected_reel = None;
                                wb.locations_form.selected_to_location = None;
                                wb.locations_form.selected_move = None;
                                wb.locations_form.last_result = None;
                                wb.locations_form.pending_move.clear();
                                wb.locations_form.pending_post.clear();
                            }
                            cx.notify();
                        },
                    )
                })),
        )
        .child(render_zones(wb, &zones, window, cx))
        .child(
            div()
                .flex()
                .flex_row()
                .gap_3()
                .items_start()
                .child(render_racks(wb, &racks, &locations, window, cx))
                .child(render_reels_and_move(wb, &locations, &reels, window, cx)),
        )
        .child(render_moves(wb, &moves, &locations, &reels, cx))
        .into_any_element()
}

fn panel(title: &'static str) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title(title))
}

fn render_zones(
    wb: &mut Workbench,
    zones: &[WarehouseZone],
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let warehouse_id = wb.locations_form.warehouse_id.unwrap();
    let selected_zone_id = wb.locations_form.selected_zone;
    let selected_zone = selected_zone_id.and_then(|id| zones.iter().find(|zone| zone.id == id));
    let zone_code = wb.locations_form.zone_code.clone().unwrap();
    let zone_name = wb.locations_form.zone_name.clone().unwrap();
    let new_zone_type = wb
        .locations_form
        .new_zone_type
        .unwrap_or(WarehouseZoneType::Normal);
    panel("仓库区域")
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("选择区域后新增货架；区域编码创建后不可修改，状态变更使用当前版本。"),
        )
        .children(zones.iter().map(|zone| {
            let id = zone.id;
            let rack_count = wb
                .warehouse_racks
                .iter()
                .filter(|rack| rack.zone_id == Some(id))
                .count();
            picker_row(
                format!("locations-zone-{id}"),
                zone.code.clone(),
                format!(
                    "{} · {} · {} 个货架 · v{}",
                    zone.name,
                    zone_type_label(zone.zone_type),
                    rack_count,
                    zone.version
                ),
                selected_zone_id == Some(id),
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    wb.locations_form.selected_zone = Some(id);
                    wb.locations_form.selected_rack = None;
                    wb.locations_form.selected_parent = None;
                    wb.locations_form.pending_zone_update.clear();
                    wb.locations_form.pending_zone_status.clear();
                    cx.notify();
                },
            )
        }))
        .child(if zones.is_empty() {
            div()
                .child("当前仓库还没有区域，请先新增。")
                .into_any_element()
        } else {
            div().into_any_element()
        })
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(field("区域编码*", &zone_code, 130.))
                .child(field("区域名称*", &zone_name, 170.)),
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
                        .text_right()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("区域类型"),
                )
                .children(
                    [
                        WarehouseZoneType::Normal,
                        WarehouseZoneType::Staging,
                        WarehouseZoneType::Quarantine,
                        WarehouseZoneType::Returns,
                        WarehouseZoneType::InTransit,
                    ]
                    .into_iter()
                    .map(|zone_type| {
                        picker_row(
                            format!("locations-zone-type-{:?}", zone_type),
                            zone_type_label(zone_type).to_string(),
                            String::new(),
                            new_zone_type == zone_type,
                            cx,
                            move |app, cx| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                wb.locations_form.new_zone_type = Some(zone_type);
                                cx.notify();
                            },
                        )
                    }),
                ),
        )
        .child(
            Button::new("locations-create-zone")
                .label("新增区域")
                .compact()
                .disabled(!can_adjust(wb))
                .on_click(cx.listener(move |app, _, window, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if !can_adjust(wb) {
                        wb.set_error("当前账号无权管理仓库区域");
                        return;
                    }
                    let mut input = CreateWarehouseZoneInput {
                        warehouse_id,
                        code: text_of(&wb.locations_form.zone_code, cx).trim().into(),
                        name: text_of(&wb.locations_form.zone_name, cx).trim().into(),
                        zone_type: wb
                            .locations_form
                            .new_zone_type
                            .unwrap_or(WarehouseZoneType::Normal),
                        idempotency_key: String::new(),
                    };
                    if input.code.is_empty() || input.name.is_empty() {
                        wb.set_error("区域编码和名称不能为空");
                        return;
                    }
                    input = wb.locations_form.pending_zone.prepare(input);
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.create_warehouse_zone(input).await });
                    if let Ok(zone) = &result {
                        wb.locations_form.selected_zone = Some(zone.id);
                        wb.locations_form.selected_rack = None;
                        wb.locations_form.selected_parent = None;
                        wb.locations_form.pending_zone.clear();
                        clear(&mut wb.locations_form.zone_code, window, cx);
                        clear(&mut wb.locations_form.zone_name, window, cx);
                    }
                    finish_action(wb, "新增区域", result.map(|_| ()), true);
                    cx.notify();
                })),
        )
        .child(selected_zone.map_or_else(
            || {
                div()
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("选择区域后可修改名称、类型或停用。")
                    .into_any_element()
            },
            |zone| {
                let zone_id = zone.id;
                let version = zone.version;
                let active = zone.is_active;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(format!(
                        "当前区域 {} · v{} · {}",
                        zone.code,
                        version,
                        if active { "启用" } else { "停用" }
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                Button::new("locations-update-zone")
                                    .label("保存区域名称/类型")
                                    .compact()
                                    .disabled(!can_adjust(wb))
                                    .on_click(cx.listener(move |app, _, _, cx| {
                                        let Some(wb) = app.workbench.as_mut() else {
                                            return;
                                        };
                                        if !can_adjust(wb) {
                                            wb.set_error("当前账号无权管理仓库区域");
                                            return;
                                        }
                                        let name = text_of(&wb.locations_form.zone_name, cx);
                                        if name.trim().is_empty() {
                                            wb.set_error("区域名称不能为空");
                                            return;
                                        }
                                        let mut input = UpdateWarehouseZoneInput {
                                            warehouse_id,
                                            zone_id,
                                            name: name.trim().into(),
                                            zone_type: wb
                                                .locations_form
                                                .new_zone_type
                                                .unwrap_or(WarehouseZoneType::Normal),
                                            expected_version: version,
                                            idempotency_key: String::new(),
                                        };
                                        input =
                                            wb.locations_form.pending_zone_update.prepare(input);
                                        let backend = wb.backend.clone();
                                        let result = wb.runtime.block_on(async move {
                                            backend.update_warehouse_zone(input).await
                                        });
                                        if result.is_ok() {
                                            wb.locations_form.pending_zone_update.clear();
                                        }
                                        finish_action(wb, "保存区域", result.map(|_| ()), true);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("locations-toggle-zone")
                                    .label(if active {
                                        "停用区域"
                                    } else {
                                        "启用区域"
                                    })
                                    .compact()
                                    .disabled(!can_adjust(wb))
                                    .on_click(cx.listener(move |app, _, _, cx| {
                                        let Some(wb) = app.workbench.as_mut() else {
                                            return;
                                        };
                                        if !can_adjust(wb) {
                                            wb.set_error("当前账号无权管理仓库区域");
                                            return;
                                        }
                                        let mut input = SetWarehouseZoneStatusInput {
                                            warehouse_id,
                                            zone_id,
                                            is_active: !active,
                                            expected_version: version,
                                            idempotency_key: String::new(),
                                        };
                                        input =
                                            wb.locations_form.pending_zone_status.prepare(input);
                                        let backend = wb.backend.clone();
                                        let result = wb.runtime.block_on(async move {
                                            backend.set_warehouse_zone_status(input).await
                                        });
                                        if result.is_ok() {
                                            wb.locations_form.pending_zone_status.clear();
                                        }
                                        finish_action(wb, "变更区域状态", result.map(|_| ()), true);
                                        cx.notify();
                                    })),
                            ),
                    )
                    .into_any_element()
            },
        ))
        .into_any_element()
}

fn render_racks(
    wb: &mut Workbench,
    racks: &[WarehouseRack],
    locations: &[WarehouseLocation],
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let warehouse_id = wb.locations_form.warehouse_id.unwrap();
    let selected_zone = wb.locations_form.selected_zone;
    let visible_racks = racks
        .iter()
        .filter(|rack| selected_zone.is_none_or(|zone_id| rack.zone_id == Some(zone_id)))
        .cloned()
        .collect::<Vec<_>>();
    let selected_rack = wb.locations_form.selected_rack;
    let selected_parent = wb.locations_form.selected_parent;
    let rack_code = wb.locations_form.rack_code.clone().unwrap();
    let rack_name = wb.locations_form.rack_name.clone().unwrap();
    let location_code = wb.locations_form.location_code.clone().unwrap();
    let location_name = wb.locations_form.location_name.clone().unwrap();
    let location_type = wb.locations_form.location_type.clone().unwrap();
    let picking_sequence = wb.locations_form.picking_sequence.clone().unwrap();
    let rack_locations = selected_rack.map_or_else(Vec::new, |rack_id| {
        locations
            .iter()
            .filter(|location| location.rack_id == rack_id)
            .cloned()
            .collect::<Vec<_>>()
    });
    panel("货架与库位树")
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("选择货架后新建库位；父级留空为顶层库位。"),
        )
        .children(visible_racks.iter().map(|rack| {
            let id = rack.id;
            picker_row(
                format!("locations-rack-{id}"),
                rack.code.clone(),
                format!(
                    "{} · {} 个库位{}",
                    rack.name,
                    locations
                        .iter()
                        .filter(|location| location.rack_id == id)
                        .count(),
                    if rack.is_active { "" } else { " · 已停用" }
                ),
                selected_rack == Some(id),
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    wb.locations_form.selected_rack = Some(id);
                    wb.locations_form.selected_parent = None;
                    cx.notify();
                },
            )
        }))
        .child(if visible_racks.is_empty() {
            div().child("当前区域还没有货架。").into_any_element()
        } else {
            div().into_any_element()
        })
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(field("货架编码*", &rack_code, 120.))
                .child(field("货架名称*", &rack_name, 160.))
                .child(
                    Button::new("locations-create-rack")
                        .label("新增货架")
                        .compact()
                        .disabled(!can_adjust(wb) || selected_zone.is_none())
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if !can_adjust(wb) {
                                wb.set_error("当前账号无权管理货架/库位");
                                return;
                            }
                            let mut input = CreateWarehouseRackInput {
                                warehouse_id,
                                code: text_of(&wb.locations_form.rack_code, cx).trim().into(),
                                name: text_of(&wb.locations_form.rack_name, cx).trim().into(),
                                idempotency_key: String::new(),
                            };
                            if input.code.is_empty() || input.name.is_empty() {
                                wb.set_error("货架编码和名称不能为空");
                                return;
                            }
                            input = wb.locations_form.pending_rack.prepare(input);
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend.create_warehouse_rack(input).await
                            });
                            if result.is_ok() {
                                wb.locations_form.pending_rack.clear();
                                clear(&mut wb.locations_form.rack_code, window, cx);
                                clear(&mut wb.locations_form.rack_name, window, cx);
                            }
                            finish_action(wb, "新增货架", result.map(|_| ()), true);
                            cx.notify();
                        })),
                ),
        )
        .child(
            div()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(section_title("库位")),
        )
        .children(sorted_locations(&rack_locations).iter().map(|location| {
            let id = location.id;
            let depth = location_depth(location.clone(), &rack_locations);
            let prefix = if depth == 0 {
                String::new()
            } else {
                format!("{}└ ", "　".repeat(depth))
            };
            picker_row(
                format!("locations-location-{id}"),
                format!("{prefix}{}", location.code),
                format!(
                    "{} · {} · 顺序 {}{}",
                    location.name,
                    location.location_type,
                    location.picking_sequence,
                    if location.is_active {
                        ""
                    } else {
                        " · 已停用"
                    }
                ),
                selected_parent == Some(id),
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    wb.locations_form.selected_parent =
                        if wb.locations_form.selected_parent == Some(id) {
                            None
                        } else {
                            Some(id)
                        };
                    cx.notify();
                },
            )
        }))
        .child(if selected_rack.is_none() {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("先选择货架。")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .child(div().text_color(color(theme::TEXT_SECONDARY)).child(
                    if selected_parent.is_some() {
                        "父级：已选库位；再次单击可取消父级。"
                    } else {
                        "父级：无（顶层库位）"
                    },
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .child(field("库位编码*", &location_code, 120.))
                        .child(field("库位名称*", &location_name, 150.))
                        .child(field("类型", &location_type, 90.))
                        .child(field("拣货顺序", &picking_sequence, 70.)),
                )
                .child(
                    Button::new("locations-create-location")
                        .label("新增库位")
                        .compact()
                        .disabled(!can_adjust(wb))
                        .on_click(cx.listener(move |app, _, window, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            if !can_adjust(wb) {
                                wb.set_error("当前账号无权管理货架/库位");
                                return;
                            }
                            let Some(rack_id) = wb.locations_form.selected_rack else {
                                wb.set_error("请先选择货架");
                                return;
                            };
                            let sequence = text_of(&wb.locations_form.picking_sequence, cx);
                            let picking_sequence = if sequence.trim().is_empty() {
                                100
                            } else {
                                match sequence.trim().parse::<i32>() {
                                    Ok(value) if value >= 0 => value,
                                    _ => {
                                        wb.set_error("拣货顺序必须是非负整数");
                                        return;
                                    }
                                }
                            };
                            let location_type = text_of(&wb.locations_form.location_type, cx);
                            let mut input = CreateWarehouseLocationInput {
                                warehouse_id,
                                rack_id,
                                parent_id: wb.locations_form.selected_parent,
                                code: text_of(&wb.locations_form.location_code, cx).trim().into(),
                                name: text_of(&wb.locations_form.location_name, cx).trim().into(),
                                location_type: if location_type.trim().is_empty() {
                                    "storage".into()
                                } else {
                                    location_type.trim().into()
                                },
                                picking_sequence,
                                is_active: true,
                                idempotency_key: String::new(),
                            };
                            if input.code.is_empty() || input.name.is_empty() {
                                wb.set_error("库位编码和名称不能为空");
                                return;
                            }
                            input = wb.locations_form.pending_location.prepare(input);
                            let backend = wb.backend.clone();
                            let result = wb.runtime.block_on(async move {
                                backend.create_warehouse_location(input).await
                            });
                            if result.is_ok() {
                                wb.locations_form.pending_location.clear();
                                clear(&mut wb.locations_form.location_code, window, cx);
                                clear(&mut wb.locations_form.location_name, window, cx);
                                clear(&mut wb.locations_form.location_type, window, cx);
                                clear(&mut wb.locations_form.picking_sequence, window, cx);
                            }
                            finish_action(wb, "新增库位", result.map(|_| ()), true);
                            cx.notify();
                        })),
                )
                .into_any_element()
        })
        .into_any_element()
}

fn render_reels_and_move(
    wb: &mut Workbench,
    locations: &[WarehouseLocation],
    reels: &[CableReel],
    _window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let warehouse_id = wb.locations_form.warehouse_id.unwrap();
    let selected_reel_id = wb.locations_form.selected_reel;
    let selected_to = wb.locations_form.selected_to_location;
    let current_location = selected_reel(wb, reels)
        .and_then(|reel| reel.location_id)
        .unwrap_or_default();
    let destinations = locations
        .iter()
        .filter(|location| {
            location_is_selectable(wb, location, warehouse_id)
                && Some(location.id) != Some(current_location)
        })
        .cloned()
        .collect::<Vec<_>>();
    let document_no = wb.locations_form.document_no.clone().unwrap();
    let reason = wb.locations_form.reason.clone().unwrap();
    let selected = selected_reel(wb, reels).cloned();
    panel("盘号当前库位与新建移库单")
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("选择盘号后，来源库位取当前投影；目的库位仅显示当前仓库启用库位。"),
        )
        .children(reels.iter().map(|reel| {
            let id = reel.id;
            let location = crate::views::reel_table::reel_location_label(reel, locations);
            picker_row(
                format!("locations-reel-{id}"),
                reel.reel_code.clone(),
                format!(
                    "库位 {location} · 剩余 {} 米 · {}{}",
                    reel.remaining_length,
                    reel.status.as_code(),
                    if movable_reel(reel, warehouse_id) {
                        ""
                    } else {
                        " · 不可移库"
                    }
                ),
                selected_reel_id == Some(id),
                cx,
                move |app, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    wb.locations_form.selected_reel = Some(id);
                    wb.locations_form.selected_to_location = None;
                    wb.locations_form.pending_move.clear();
                    cx.notify();
                },
            )
        }))
        .child(if reels.is_empty() {
            div().child("当前仓库没有盘号。").into_any_element()
        } else {
            div().into_any_element()
        })
        .child(
            div()
                .border_b_1()
                .border_color(color(theme::BORDER))
                .child(section_title("同仓移库")),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(field("移库单号*", &document_no, 180.))
                .child(field("移库原因*", &reason, 240.)),
        )
        .child(
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child(match selected {
                    Some(reel) => format!(
                        "来源：{} · 盘号版本 {} · 剩余成本 {}",
                        crate::views::reel_table::reel_location_label(&reel, locations),
                        reel.version,
                        reel.remaining_cost_value
                    ),
                    None => "来源：请选择盘号".into(),
                }),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(
                    div()
                        .w(px(110.))
                        .text_right()
                        .text_color(color(theme::TEXT_SECONDARY))
                        .child("目的库位*"),
                )
                .children(destinations.iter().map(|location| {
                    let id = location.id;
                    picker_row(
                        format!("locations-destination-{id}"),
                        location.code.clone(),
                        location.name.clone(),
                        selected_to == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.locations_form.selected_to_location = Some(id);
                            cx.notify();
                        },
                    )
                })),
        )
        .child(
            Button::new("locations-create-move")
                .label("创建移库单")
                .compact()
                .disabled(!can_adjust(wb))
                .on_click(cx.listener(move |app, _, window, cx| {
                    let Some(wb) = app.workbench.as_mut() else {
                        return;
                    };
                    if !can_adjust(wb) {
                        wb.set_error("当前账号无权创建或过账移库单");
                        return;
                    }
                    let mut input = match build_move_input(wb, cx) {
                        Ok(input) => input,
                        Err(message) => {
                            wb.set_error(message);
                            cx.notify();
                            return;
                        }
                    };
                    input = wb.locations_form.pending_move.prepare(input);
                    let backend = wb.backend.clone();
                    let result = wb
                        .runtime
                        .block_on(async move { backend.create_reel_location_move(input).await });
                    if let Ok(movement) = &result {
                        wb.locations_form.selected_move = Some(movement.id);
                    }
                    if result.is_ok() {
                        wb.locations_form.pending_move.clear();
                        clear(&mut wb.locations_form.document_no, window, cx);
                        clear(&mut wb.locations_form.reason, window, cx);
                        wb.locations_form.selected_to_location = None;
                    }
                    finish_action(wb, "创建移库单", result.map(|_| ()), true);
                    cx.notify();
                })),
        )
        .into_any_element()
}

fn render_moves(
    wb: &mut Workbench,
    moves: &[ReelLocationMove],
    locations: &[WarehouseLocation],
    reels: &[CableReel],
    cx: &mut Context<CablePilotApp>,
) -> AnyElement {
    let mut ordered = moves.to_vec();
    ordered.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| right.document_no.cmp(&left.document_no))
    });
    let selected_id = wb.locations_form.selected_move;
    let selected = selected_id.and_then(|id| moves.iter().find(|movement| movement.id == id));
    let label = |id: Uuid| {
        locations
            .iter()
            .find(|location| location.id == id)
            .map(|location| location.code.clone())
            .unwrap_or_else(|| id.to_string())
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .border_1()
        .border_color(color(theme::BORDER))
        .rounded_sm()
        .child(section_title("移库单与过账结果"))
        .child(if ordered.is_empty() {
            div()
                .text_color(color(theme::TEXT_SECONDARY))
                .child("当前仓库还没有同仓移库单。")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(ordered.iter().map(|movement| {
                    let id = movement.id;
                    let reel_code = reels
                        .iter()
                        .find(|reel| reel.id == movement.reel_id)
                        .map(|reel| reel.reel_code.clone())
                        .unwrap_or_else(|| movement.reel_id.to_string());
                    picker_row(
                        format!("locations-move-{id}"),
                        movement.document_no.clone(),
                        format!(
                            "{} · {} → {} · {} · v{}",
                            reel_code,
                            label(movement.from_location_id),
                            label(movement.to_location_id),
                            movement.status.as_code(),
                            movement.version
                        ),
                        selected_id == Some(id),
                        cx,
                        move |app, cx| {
                            let Some(wb) = app.workbench.as_mut() else {
                                return;
                            };
                            wb.locations_form.selected_move = Some(id);
                            wb.locations_form.last_result = None;
                            cx.notify();
                        },
                    )
                }))
                .into_any_element()
        })
        .child(selected.map_or_else(
            || {
                div()
                    .child("选择移库单查看版本与过账操作。")
                    .into_any_element()
            },
            |movement| {
                let movement_id = movement.id;
                let reel = reels.iter().find(|reel| reel.id == movement.reel_id);
                let reel_version = reel.map_or(0, |reel| reel.version);
                let can_post = can_adjust(wb)
                    && movement.status == ReelLocationMoveStatus::Draft
                    && reel.is_some();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(format!(
                        "单据 {} · 盘号版本 {} · 原因 {}",
                        movement.document_no, reel_version, movement.reason
                    ))
                    .child(
                        Button::new("locations-post-move")
                            .label("按当前版本过账")
                            .compact()
                            .disabled(!can_post)
                            .on_click(cx.listener(move |app, _, _, cx| {
                                let Some(wb) = app.workbench.as_mut() else {
                                    return;
                                };
                                if !can_adjust(wb) {
                                    wb.set_error("当前账号无权限过账移库单");
                                    return;
                                }
                                let Some(movement) = wb
                                    .reel_location_moves
                                    .iter()
                                    .find(|movement| movement.id == movement_id)
                                    .cloned()
                                else {
                                    wb.set_error("移库单已不存在，请刷新");
                                    return;
                                };
                                if movement.status != ReelLocationMoveStatus::Draft {
                                    wb.set_error("只有草稿移库单可以过账");
                                    return;
                                }
                                let Some(reel) = wb
                                    .reels
                                    .iter()
                                    .find(|reel| reel.id == movement.reel_id)
                                    .cloned()
                                else {
                                    wb.set_error("盘号已不存在，请刷新");
                                    return;
                                };
                                let mut input = PostReelLocationMoveInput {
                                    move_id: movement.id,
                                    expected_document_version: movement.version,
                                    expected_reel_version: reel.version,
                                    idempotency_key: String::new(),
                                };
                                input = wb.locations_form.pending_post.prepare(input);
                                let backend = wb.backend.clone();
                                let result = wb.runtime.block_on(async move {
                                    backend.post_reel_location_move(input).await
                                });
                                if let Ok(result) = &result {
                                    wb.locations_form.last_result = Some(result.clone());
                                }
                                if result.is_ok() {
                                    wb.locations_form.pending_post.clear();
                                }
                                finish_action(wb, "过账移库单", result.map(|_| ()), true);
                                cx.notify();
                            })),
                    )
                    .into_any_element()
            },
        ))
        .child(wb.locations_form.last_result.as_ref().map_or_else(
            || div().into_any_element(),
            |result| {
                let net_quantity =
                    result.transfer_out.quantity_delta + result.transfer_in.quantity_delta;
                let net_cost = result.transfer_out.cost_delta + result.transfer_in.cost_delta;
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .border_t_1()
                    .border_color(color(theme::BORDER))
                    .child(format!(
                        "成对流水：{} / {} · 净量 {} · 净成本 {}",
                        result.transfer_out.id,
                        result.transfer_in.id,
                        net_quantity.normalize(),
                        net_cost.value().normalize()
                    ))
                    .child(format!(
                        "过账后盘号 {} · 库位 {} · v{}",
                        result.reel.reel_code,
                        crate::views::reel_table::reel_location_label(
                            &result.reel,
                            &wb.warehouse_locations
                        ),
                        result.reel.version
                    ))
                    .into_any_element()
            },
        ))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{location_depth, movable_reel, sorted_locations};
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::location::{WarehouseLocation, WarehouseRack};
    use cablepilot_core::domain::quantity::{Meters, Money};
    use cablepilot_core::domain::reel::{CableReel, NewReel, QualityStatus, ReelStatus};
    use rust_decimal::Decimal;

    fn location(rack: &WarehouseRack, code: &str, parent: Option<uuid::Uuid>) -> WarehouseLocation {
        let mut value = WarehouseLocation::new(
            rack.tenant_id,
            rack.organization_id,
            rack.warehouse_id,
            rack,
            code,
        )
        .unwrap();
        value.parent_id = parent;
        value
    }

    #[test]
    fn parent_locations_sort_after_their_parent_and_keep_depth() {
        let rack = WarehouseRack::new(new_id(), new_id(), new_id(), "A").unwrap();
        let parent = location(&rack, "A-01", None);
        let child = location(&rack, "A-01-01", Some(parent.id));
        let sibling = location(&rack, "A-02", None);
        let sorted = sorted_locations(&[sibling.clone(), child.clone(), parent.clone()]);
        assert_eq!(sorted[0].id, parent.id);
        assert_eq!(sorted[1].id, child.id);
        assert_eq!(sorted[2].id, sibling.id);
        assert_eq!(location_depth(child, &sorted), 1);
    }

    #[test]
    fn only_released_available_unreserved_located_reels_can_move() {
        let reel = CableReel::receive(NewReel {
            tenant_id: new_id(),
            sku_id: new_id(),
            warehouse_id: new_id(),
            location_id: Some(new_id()),
            reel_code: "R-LOCATION".into(),
            lot_code: None,
            length: Meters::new(Decimal::from(10), "m").unwrap(),
            cost_value: Money::rounded(Decimal::from(100)),
            quality_status: QualityStatus::Released,
        })
        .unwrap();
        assert!(movable_reel(&reel, reel.warehouse_id));
        let mut blocked = reel.clone();
        blocked.reserved_length = Meters::new(Decimal::from(1), "m").unwrap();
        assert!(!movable_reel(&blocked, reel.warehouse_id));
        let mut wrong_warehouse = reel.clone();
        wrong_warehouse.warehouse_id = new_id();
        assert!(!movable_reel(&wrong_warehouse, reel.warehouse_id));
        let mut frozen = reel;
        frozen.status = ReelStatus::Frozen;
        assert!(!movable_reel(&frozen, frozen.warehouse_id));
    }
}
