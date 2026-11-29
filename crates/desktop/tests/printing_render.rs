use cablepilot_core::domain::ids::{new_id, OrganizationId, TenantId, UserId};
use cablepilot_core::domain::print::{
    prepare, PrintCommand, PrintContext, PrintDocumentRef, PrintMargins, PrintOrientation,
    PrintPaper, PrintSourceType, PrintTemplateRef,
};
use cablepilot_desktop::printing::{
    a4, a5, render_snapshot, validate_font, FONT_FAMILY, FONT_SHA256,
};
use serde_json::json;
use time::{macros::datetime, OffsetDateTime};
use uuid::Uuid;

fn snapshot(
    paper: PrintPaper,
    orientation: PrintOrientation,
    line_count: usize,
    show_price: bool,
) -> cablepilot_core::domain::print::PrintSnapshot {
    let lines: Vec<_> = (0..line_count)
        .map(|index| {
            let mut line = json!({
                "line_no": index + 1,
                "sku_code": "RVVP-7×0.75",
                "name": "铜芯聚乙烯绝缘聚氯乙烯护套屏蔽软电缆，工程预留长度",
                "unit": "m",
                "ordered_qty": "123.456",
                "delivered_qty": "12",
            });
            if show_price {
                line["unit_price"] = json!("18.25");
                line["amount"] = json!("2253.072");
            }
            line
        })
        .collect();
    let mut dto = json!({
        "schema_version": 1,
        "document_type": "sales_order",
        "company": { "name": "缆擎线缆科技有限公司" },
        "order": {
            "id": new_id(),
            "document_no": "SO-202611-000123",
            "document_date": "2026-11-28",
            "status": "approved",
            "approval_status": "approved",
            "version": 3,
            "warehouse_id": new_id(),
            "note": "中文备注：请按客户要求分盘配送，并附材质检验报告。"
        },
        "customer": {
            "id": new_id(),
            "code": "C-001",
            "legal_name": "华东建设工程有限公司",
            "display_name": "华东建设",
            "phone": null
        },
        "warehouse": { "code": "WH-01", "name": "一号成品仓" },
        "lines": lines,
    });
    if show_price {
        dto["total_amount"] = json!("2253.072");
    }
    prepare_snapshot(PrintSourceType::SalesOrder, dto, paper, orientation)
        .snapshot()
        .clone()
}

fn prepare_snapshot(
    source_type: PrintSourceType,
    dto: serde_json::Value,
    paper: PrintPaper,
    orientation: PrintOrientation,
) -> cablepilot_core::domain::print::PrintJob {
    prepare(
        PrintDocumentRef {
            source_type,
            source_id: new_id(),
            source_version: 3,
        },
        dto,
        PrintTemplateRef {
            template_id: Uuid::from_u128(match source_type {
                PrintSourceType::SalesQuote => 0x8ac4e62f_7b19_4d86_a30d_f64b39d7c521,
                PrintSourceType::QualityInspection => 0xf27b8c15_90a6_4f2d_b1a7_5e42c3d986ab,
                PrintSourceType::SalesOrder => 0x7d8511b4_d9a2_4b32_9d44_3fd7272db610,
                PrintSourceType::PurchaseOrder => 0xb0be1d1c_9a6f_4c86_8d42_b732d54c8c21,
                PrintSourceType::GoodsReceipt => 0x18b4d7ca_4658_4f6a_9db1_14dcad781201,
                PrintSourceType::SalesDelivery => 0x940d3e62_7c25_4f58_8a1e_bbc19816f502,
                PrintSourceType::TransferOrder => 0x6c2e95a0_51f4_4cc7_b641_7f225e730903,
                PrintSourceType::Reel => 0xc761a935_04d8_4b6f_8a9e_0fe343a51104,
                PrintSourceType::StockCount => 0x2af8_b465_03c1_47de_a75d_81c2_c7bb_9105,
                PrintSourceType::PartnerStatement => 0xe5a9134d_78d2_4c68_b6f0_12b8547ea906,
            }),
            template_version: 1,
        },
        PrintCommand {
            paper,
            orientation,
            margins: PrintMargins {
                top_mm: 12,
                right_mm: 12,
                bottom_mm: 12,
                left_mm: 12,
            },
            copies: 2,
            font_family: FONT_FAMILY.into(),
            font_sha256: FONT_SHA256.into(),
            logo_sha256: None,
        },
        PrintContext {
            tenant_id: TenantId::new_v4(),
            organization_id: OrganizationId::new_v4(),
            actor_user_id: UserId::new_v4(),
            terminal_id: "render-test".into(),
            prepared_at: datetime!(2026-11-28 10:00 UTC),
        },
    )
    .unwrap()
}

fn purchase_snapshot(
    paper: PrintPaper,
    orientation: PrintOrientation,
    line_count: usize,
    show_cost: bool,
) -> cablepilot_core::domain::print::PrintSnapshot {
    let lines: Vec<_> = (0..line_count)
        .map(|index| {
            let mut line = json!({
                "line_no": index + 1,
                "sku_code": "RVVP-7×0.75",
                "name": "铜芯聚乙烯绝缘聚氯乙烯护套屏蔽软电缆，采购盘具",
                "unit": "m",
                "reel_count": 8,
                "expected_length": "1234.567",
                "received_reels": 3,
            });
            if show_cost {
                line["unit_cost"] = json!("2253.07");
                line["line_amount"] = json!("18024.56");
            }
            line
        })
        .collect();
    let mut dto = json!({
        "schema_version": 1,
        "document_type": "purchase_order",
        "company": { "name": "缆擎线缆科技有限公司" },
        "document": {
            "id": new_id(),
            "document_no": "PO-202611-000123",
            "document_date": "2026-11-28",
            "status": "approved",
            "version": 3,
            "warehouse_id": new_id(),
            "note": "中文备注：请按采购要求分盘到货，并附材质检验报告。"
        },
        "supplier": {
            "id": new_id(),
            "code": "S-001",
            "legal_name": "华东线材供应有限公司",
            "display_name": "华东线材",
            "phone": null
        },
        "warehouse": { "code": "WH-01", "name": "一号原料仓" },
        "lines": lines,
    });
    if show_cost {
        dto["total_amount"] = json!("18024.56");
    }
    prepare_snapshot(PrintSourceType::PurchaseOrder, dto, paper, orientation)
        .snapshot()
        .clone()
}

fn extended_dto(document_type: &str, line_count: usize) -> serde_json::Value {
    let line = match document_type {
        "sales_quote" => json!({
            "line_no": 1, "sku_code": "YJV-3×6", "name": "交联聚乙烯绝缘聚氯乙烯护套电力电缆",
            "unit": "m", "quoted_qty": "800", "unit_price": "25.50", "amount": "20400.00"
        }),
        "quality_inspection" => json!({
            "line_no": 1, "sku_code": "YJV-3×6", "name": "交联聚乙烯绝缘聚氯乙烯护套电力电缆",
            "unit": "m", "reel_code": "R-202611-005", "lot_code": "L-261132",
            "original_length": "1000", "remaining_length": "760", "reserved_length": "0",
            "quality_status": "quarantined", "status": "frozen"
        }),
        "goods_receipt" => json!({
            "line_no": 1, "sku_code": "NH-YJV-4×16", "name": "耐火交联聚乙烯绝缘聚氯乙烯护套电力电缆",
            "unit": "m", "specification": "4×16 mm²", "reel_code": "R-202611-001", "lot_code": "L-261128",
            "received_length": "1234.567", "received_qty": "1234.567", "quality_status": "released"
        }),
        "sales_delivery" => json!({
            "line_no": 1, "sku_code": "RVVP-4×0.5", "name": "铜芯聚乙烯绝缘聚氯乙烯护套屏蔽软电缆",
            "unit": "m", "specification": "4×0.5 mm²", "reel_code": "R-202611-002", "lot_code": "L-261129",
            "delivered_qty": "456.78", "quality_status": "released"
        }),
        "transfer_order" => json!({
            "line_no": 1, "sku_code": "YJV-3×6", "name": "交联聚乙烯绝缘聚氯乙烯护套电力电缆",
            "unit": "m", "reel_code": "R-202611-003", "lot_code": "L-261130",
            "planned_qty": "800", "shipped_qty": "760", "received_qty": "750", "difference": "-10", "quality_status": "released"
        }),
        "stock_count" => json!({
            "line_no": 1, "sku_code": "RVV-2×1.5", "name": "铜芯聚氯乙烯绝缘聚氯乙烯护套软电缆",
            "unit": "m", "reel_code": "R-202611-004", "lot_code": "L-261131",
            "book_qty": "321.25", "counted_qty": "999", "difference": "678"
        }),
        "partner_statement" => json!({
            "document_no": "SD-202610-000088", "document_date": "2026-10-08", "due_date": "2026-11-08",
            "amount": "12500.00", "settled_amount": "8000.00", "outstanding": "4500.00",
            "note": "十月工程电缆货款"
        }),
        _ => unreachable!(),
    };
    let lines: Vec<_> = (0..line_count)
        .map(|index| {
            let mut value = line.clone();
            if document_type == "partner_statement" {
                value["document_no"] = json!(format!("SD-202610-{:06}", index + 88));
            }
            value
        })
        .collect();
    let mut dto = json!({
        "schema_version": 1,
        "document_type": document_type,
        "company": { "name": "缆擎线缆科技有限公司" },
        "document": {
            "id": new_id(), "document_no": format!("{document_type}-202611-000001"),
            "document_date": "2026-11-28", "status": "posted", "version": 3,
            "note": "中文备注：请核对规格、批次与数量，并保留扫描凭证。"
        },
        "lines": lines,
    });
    match document_type {
        "sales_quote" => {
            dto["document"]["valid_until"] = json!("2026-12-31");
            dto["customer"] = json!({ "legal_name": "华东建设工程有限公司", "code": "C-001" });
            dto["warehouse"] = json!({ "code": "WH-02", "name": "二号成品仓" });
            dto["total_amount"] = json!("20400.00");
        }
        "quality_inspection" => {
            dto["warehouse"] = json!({ "code": "WH-02", "name": "二号成品仓" });
            dto["reel"] = json!({
                "id": new_id(), "reel_code": "R-202611-005", "lot_code": "L-261132"
            });
            dto["inspection"] = json!({
                "submitted_by": new_id(), "submitted_at": "2026-11-28T09:30:00Z",
                "approved_by": new_id(), "decided_at": "2026-11-28T10:00:00Z",
                "decision_reason": "外观与长度复核合格", "scrap_disposition": null
            });
        }
        "goods_receipt" => {
            dto["supplier"] = json!({ "legal_name": "华东线材供应有限公司", "code": "S-001", "phone": "13800001111" });
            dto["warehouse"] = json!({ "code": "WH-01", "name": "一号原料仓" });
        }
        "sales_delivery" => {
            dto["customer"] = json!({ "legal_name": "华东建设工程有限公司", "code": "C-001" });
            dto["warehouse"] = json!({ "code": "WH-02", "name": "二号成品仓" });
        }
        "transfer_order" => {
            dto["from_warehouse"] = json!({ "code": "WH-02", "name": "二号成品仓" });
            dto["to_warehouse"] = json!({ "code": "WH-03", "name": "在建工程仓" });
        }
        "stock_count" => dto["warehouse"] = json!({ "code": "WH-02", "name": "二号成品仓" }),
        "partner_statement" => {
            dto["partner"] = json!({ "legal_name": "华东建设工程有限公司", "code": "C-001", "phone": "13900002222" });
            dto["total_amount"] = json!("12500.00");
            dto["totals"] = json!({ "amount": "12500.00", "settled_amount": "8000.00", "outstanding": "4500.00" });
        }
        _ => unreachable!(),
    }
    dto
}

fn extended_snapshot(
    document_type: &str,
    paper: PrintPaper,
    orientation: PrintOrientation,
    line_count: usize,
) -> cablepilot_core::domain::print::PrintSnapshot {
    let source_type = PrintSourceType::from_code(document_type).unwrap();
    prepare_snapshot(
        source_type,
        extended_dto(document_type, line_count),
        paper,
        orientation,
    )
    .snapshot()
    .clone()
}

fn reel_dto(with_cost: bool) -> serde_json::Value {
    let mut dto = json!({
        "schema_version": 1,
        "document_type": "reel",
        "company": { "name": "缆擎线缆科技有限公司" },
        "reel": {
            "id": new_id(), "reel_code": "R-202611-000888", "lot_code": "L-261128-A",
            "original_length": "5000.00", "remaining_length": "2345.67", "reserved_length": "800.00",
            "quality_status": "released", "status": "available", "version": 7
        },
        "sku": { "code": "YJV-3×6+1×4", "name": "交联聚乙烯绝缘聚氯乙烯护套电力电缆", "specification": "3×6+1×4 mm²" },
        "warehouse": { "code": "WH-02", "name": "二号成品仓" },
    });
    if with_cost {
        dto["cost"] = json!({ "unit_cost": "12.34", "cost_value": "28950.00" });
    }
    dto
}

fn rendered_text(rendered: &cablepilot_desktop::printing::RenderedDocument) -> Vec<String> {
    rendered
        .pages
        .iter()
        .flat_map(|page| page.texts.iter().map(|text| text.text.clone()))
        .collect()
}

fn rendered_joined(rendered: &cablepilot_desktop::printing::RenderedDocument) -> String {
    rendered_text(rendered).concat()
}

fn assert_page_numbers(rendered: &cablepilot_desktop::printing::RenderedDocument) {
    for (index, page) in rendered.pages.iter().enumerate() {
        assert!(page.texts.iter().any(|text| text.text.contains(&format!(
            "第 {} / {} 页",
            index + 1,
            rendered.pages.len()
        ))));
        assert!(page
            .texts
            .iter()
            .all(|text| text.x_mm >= 0. && text.x_mm <= page.width_mm));
        assert!(page
            .texts
            .iter()
            .all(|text| text.y_mm >= 0. && text.y_mm <= page.height_mm));
    }
}

#[test]
fn embedded_chinese_font_and_a4_pdf_render() {
    validate_font().unwrap();
    let rendered = render_snapshot(&snapshot(a4(), PrintOrientation::Portrait, 3, true)).unwrap();
    assert_eq!(rendered.pages.len(), 1);
    assert_eq!(rendered.pages[0].width_mm, 210.);
    assert_eq!(rendered.pages[0].height_mm, 297.);
    assert!(rendered.pdf.starts_with(b"%PDF-"));
    assert!(rendered.pdf.len() > 100_000);
    assert!(rendered.sha256.len() == 64);
    let text: Vec<_> = rendered.pages[0]
        .texts
        .iter()
        .map(|item| item.text.as_str())
        .collect();
    assert!(text.contains(&"缆擎线缆科技有限公司"));
    assert!(text.contains(&"销售订单"));
    assert!(text.contains(&"¥ 2253.072"));
    assert!(text.iter().any(|value| value.contains("第 1 / 1 页")));
    assert!(rendered.pages[0].squares.len() > 100);
}

#[test]
fn a5_landscape_paginates_and_redacted_prices_are_absent() {
    let rendered =
        render_snapshot(&snapshot(a5(), PrintOrientation::Landscape, 70, false)).unwrap();
    assert!(rendered.pages.len() > 1);
    assert_eq!(rendered.pages[0].width_mm, 210.);
    assert_eq!(rendered.pages[0].height_mm, 148.);
    for (index, page) in rendered.pages.iter().enumerate() {
        assert!(page.texts.iter().any(|text| text.text.contains(&format!(
            "第 {} / {} 页",
            index + 1,
            rendered.pages.len()
        ))));
        assert!(!page
            .texts
            .iter()
            .any(|text| text.text == "单价" || text.text == "金额" || text.text == "合计金额"));
        assert!(page
            .texts
            .iter()
            .all(|text| text.x_mm >= 0. && text.x_mm <= page.width_mm));
    }
}

#[test]
fn purchase_chinese_pdf_renders_fields_and_costs() {
    let rendered = render_snapshot(&purchase_snapshot(
        a4(),
        PrintOrientation::Portrait,
        3,
        true,
    ))
    .unwrap();
    assert_eq!(rendered.pages.len(), 1);
    assert_eq!(rendered.pages[0].width_mm, 210.);
    assert_eq!(rendered.pages[0].height_mm, 297.);
    assert!(rendered.pdf.starts_with(b"%PDF-"));
    assert!(rendered.pdf.len() > 100_000);
    assert_eq!(rendered.sha256.len(), 64);
    let text: Vec<_> = rendered.pages[0]
        .texts
        .iter()
        .map(|item| item.text.as_str())
        .collect();
    let joined = text.concat();
    for expected in [
        "缆擎线缆科技有限公司",
        "采购订单",
        "PO-202611-000123",
        "供应商",
        "华东线材供应有限公司",
        "一号原料仓",
        "2026-11-28",
        "approved",
        "盘数",
        "预期长度",
        "到货盘数",
        "8",
        "1234.567",
        "3",
        "单价",
        "2253.07",
        "金额",
        "18024.56",
        "合计金额",
        "¥ 18024.56",
        "中文备注：请按采购要求分盘到货，并附材质检验报告。",
        "供应商签收：____________",
    ] {
        assert!(
            joined.contains(expected),
            "missing rendered text: {expected}"
        );
    }
    assert!(!text.contains(&"销售订单"));
    assert!(text.iter().any(|value| value.contains("第 1 / 1 页")));
    assert!(rendered.pages[0].squares.len() > 100);
}

#[test]
fn purchase_without_cost_omits_cost_columns_and_paginates() {
    let rendered = render_snapshot(&purchase_snapshot(
        a5(),
        PrintOrientation::Landscape,
        70,
        false,
    ))
    .unwrap();
    assert!(rendered.pages.len() > 1);
    assert_eq!(rendered.pages[0].width_mm, 210.);
    assert_eq!(rendered.pages[0].height_mm, 148.);
    for (index, page) in rendered.pages.iter().enumerate() {
        assert!(page.texts.iter().any(|text| text.text.contains(&format!(
            "第 {} / {} 页",
            index + 1,
            rendered.pages.len()
        ))));
        for absent in ["单价", "金额", "合计金额", "2253.07", "18024.56"] {
            assert!(!page.texts.iter().any(|text| text.text == absent));
        }
        assert!(page
            .texts
            .iter()
            .all(|text| text.x_mm >= 0. && text.x_mm <= page.width_mm));
    }
    for expected in ["采购订单", "供应商", "盘数", "预期长度", "到货盘数"] {
        assert!(rendered.pages[0]
            .texts
            .iter()
            .any(|text| text.text == expected));
    }
}

#[test]
fn purchase_validation_uses_actual_document_type() {
    let mut changed = purchase_snapshot(a4(), PrintOrientation::Portrait, 1, false);
    changed.redacted_dto["document"]["note"] = json!("被篡改的采购备注");
    let error = render_snapshot(&changed).unwrap_err().to_string();
    assert!(error.contains("快照"), "{error}");

    let mut unsupported = purchase_snapshot(a4(), PrintOrientation::Portrait, 1, false);
    unsupported.template.template_version = 2;
    // Retain the unsupported version and refresh the frozen snapshot hash.
    unsupported.canonical_sha256 = String::new();
    let regenerated = prepare(
        unsupported.document.clone(),
        unsupported.redacted_dto.clone(),
        unsupported.template.clone(),
        unsupported.command.clone(),
        PrintContext {
            tenant_id: unsupported.tenant_id,
            organization_id: unsupported.organization_id,
            actor_user_id: unsupported.actor_user_id,
            terminal_id: unsupported.terminal_id.clone(),
            prepared_at: OffsetDateTime::now_utc(),
        },
    )
    .unwrap();
    let error = render_snapshot(regenerated.snapshot())
        .unwrap_err()
        .to_string();
    assert!(error.contains("采购订单"), "{error}");
    assert!(!error.contains("销售订单"), "{error}");
}

#[test]
fn goods_receipt_renders_chinese_columns_and_only_authorized_costs() {
    let mut dto = extended_dto("goods_receipt", 2);
    dto["lines"][0]["unit_cost"] = json!("12.34");
    dto["lines"][0]["cost_value"] = json!("15234.56");
    dto["lines"][1]["unit_cost"] = json!("12.34");
    dto["lines"][1]["cost_value"] = json!("15234.56");
    dto["total_amount"] = json!("30469.12");
    let snapshot = prepare_snapshot(
        PrintSourceType::GoodsReceipt,
        dto.clone(),
        a4(),
        PrintOrientation::Portrait,
    )
    .snapshot()
    .clone();
    let rendered = render_snapshot(&snapshot).unwrap();
    assert!(rendered.pdf.starts_with(b"%PDF-"));
    assert!(rendered.pages[0].squares.len() > 100);
    let text = rendered_text(&rendered);
    let joined = rendered_joined(&rendered);
    for expected in [
        "收货单",
        "供应商",
        "华东线材供应有限公司",
        "一号原料仓",
        "NH-YJV-4×16",
        "耐火交联聚乙烯绝缘聚氯乙烯护套电力电缆",
        "收货长度",
        "1234.567",
        "质量",
        "单位成本",
        "12.34",
        "成本金额",
        "合计成本",
        "¥ 30469.12",
        "供应商签收：____________",
    ] {
        assert!(
            text.iter()
                .any(|value| value == expected || value.contains(expected))
                || joined.contains(expected),
            "missing: {expected}"
        );
    }
    assert_page_numbers(&rendered);

    let mut redacted = dto;
    for line in redacted["lines"].as_array_mut().unwrap() {
        line.as_object_mut().unwrap().remove("unit_cost");
        line.as_object_mut().unwrap().remove("cost_value");
    }
    redacted.as_object_mut().unwrap().remove("total_amount");
    let snapshot = prepare_snapshot(
        PrintSourceType::GoodsReceipt,
        redacted,
        a4(),
        PrintOrientation::Portrait,
    )
    .snapshot()
    .clone();
    let text = rendered_text(&render_snapshot(&snapshot).unwrap());
    for absent in [
        "单位成本",
        "成本金额",
        "合计成本",
        "12.34",
        "15234.56",
        "30469.12",
    ] {
        assert!(
            !text.iter().any(|value| value.contains(absent)),
            "redacted value leaked: {absent}"
        );
    }
}

#[test]
fn goods_receipt_accepts_service_dto_without_supplier_or_received_qty() {
    let mut dto = extended_dto("goods_receipt", 1);
    dto.as_object_mut().unwrap().remove("supplier");
    dto["lines"][0]
        .as_object_mut()
        .unwrap()
        .remove("received_qty");
    dto["lines"][0]["cost_value"] = json!("15234.56");
    let rendered = render_snapshot(&extended_snapshot_with_dto(
        "goods_receipt",
        dto,
        a4(),
        PrintOrientation::Portrait,
    ))
    .unwrap();
    let text = rendered_text(&rendered);
    assert!(text.iter().any(|value| value == "成本金额"));
    assert!(text.iter().any(|value| value == "15234.56"));
    assert!(!text.iter().any(|value| value == "单位成本"));
    assert!(!text.iter().any(|value| value == "供应商"));
}

#[test]
fn sales_delivery_renders_and_paginates_with_redacted_prices() {
    let mut dto = extended_dto("sales_delivery", 70);
    dto["lines"][0]["unit_price"] = json!("18.25");
    dto["lines"][0]["line_amount"] = json!("8336.76");
    dto["total_amount"] = json!("8336.76");
    let rendered = render_snapshot(&extended_snapshot_with_dto(
        "sales_delivery",
        dto,
        a5(),
        PrintOrientation::Landscape,
    ))
    .unwrap();
    assert!(rendered.pages.len() > 1);
    assert_page_numbers(&rendered);
    let text = rendered_text(&rendered);
    for expected in [
        "销售出库单",
        "客户",
        "华东建设工程有限公司",
        "二号成品仓",
        "出库数量",
        "456.78",
        "单价",
        "18.25",
        "金额",
        "¥ 8336.76",
        "客户签收：____________",
    ] {
        assert!(
            text.iter().any(|value| value.contains(expected)),
            "missing: {expected}"
        );
    }

    let rendered = render_snapshot(&extended_snapshot(
        "sales_delivery",
        a5(),
        PrintOrientation::Landscape,
        70,
    ))
    .unwrap();
    assert!(rendered.pages.len() > 1);
    assert_page_numbers(&rendered);
    let text = rendered_text(&rendered);
    for absent in ["单价", "金额", "合计金额", "18.25", "8336.76"] {
        assert!(
            !text.iter().any(|value| value == absent),
            "redacted value leaked: {absent}"
        );
    }
}

fn extended_snapshot_with_dto(
    document_type: &str,
    dto: serde_json::Value,
    paper: PrintPaper,
    orientation: PrintOrientation,
) -> cablepilot_core::domain::print::PrintSnapshot {
    prepare_snapshot(
        PrintSourceType::from_code(document_type).unwrap(),
        dto,
        paper,
        orientation,
    )
    .snapshot()
    .clone()
}

#[test]
fn transfer_order_shows_both_warehouses_and_paginates() {
    let rendered = render_snapshot(&extended_snapshot(
        "transfer_order",
        a5(),
        PrintOrientation::Landscape,
        70,
    ))
    .unwrap();
    assert!(rendered.pages.len() > 1);
    assert_page_numbers(&rendered);
    let text = rendered_text(&rendered);
    for expected in [
        "调拨单",
        "调出仓库",
        "二号成品仓",
        "调入仓库",
        "在建工程仓",
        "计划数量",
        "800",
        "实发数量",
        "760",
        "实收数量",
        "750",
        "差异",
        "-10",
        "调出：________________",
        "调入：________________",
    ] {
        assert!(
            text.iter().any(|value| value.contains(expected)),
            "missing: {expected}"
        );
    }
    assert!(rendered.pages.last().unwrap().squares.len() > 100);
    assert!(!rendered.pages[..rendered.pages.len() - 1]
        .iter()
        .any(|page| !page.squares.is_empty()));
}

#[test]
fn stock_count_is_a_blank_worksheet_and_paginates() {
    let rendered = render_snapshot(&extended_snapshot(
        "stock_count",
        a5(),
        PrintOrientation::Landscape,
        70,
    ))
    .unwrap();
    assert!(rendered.pages.len() > 1);
    assert_page_numbers(&rendered);
    let text = rendered_text(&rendered);
    for expected in [
        "盘点工作表",
        "账面数量",
        "321.25",
        "实盘数量",
        "差异",
        "盘点人：______________",
        "复核人：______________",
    ] {
        assert!(
            text.iter().any(|value| value == expected),
            "missing: {expected}"
        );
    }
    for draft in ["999", "678"] {
        assert!(
            !text.iter().any(|value| value == draft),
            "draft count leaked: {draft}"
        );
    }
    let first_page = &rendered.pages[0];
    let book_header = first_page
        .texts
        .iter()
        .find(|text| text.text == "账面数量")
        .unwrap();
    let counted_header = first_page
        .texts
        .iter()
        .find(|text| text.text == "实盘数量")
        .unwrap();
    let book_row = first_page
        .texts
        .iter()
        .find(|text| text.text == "321.25")
        .unwrap();
    assert!(counted_header.x_mm > book_header.x_mm);
    assert!(book_row.y_mm > counted_header.y_mm);
}

#[test]
fn partner_statement_renders_financial_table_and_total() {
    let rendered = render_snapshot(&extended_snapshot(
        "partner_statement",
        a4(),
        PrintOrientation::Portrait,
        3,
    ))
    .unwrap();
    assert_eq!(rendered.pages.len(), 1);
    assert_page_numbers(&rendered);
    let text = rendered_text(&rendered);
    for expected in [
        "往来对账单",
        "往来单位",
        "华东建设工程有限公司",
        "单据编号",
        "SD-202610-000088",
        "单据日期",
        "2026-10-08",
        "到期日期",
        "2026-11-08",
        "应收金额",
        "12500.00",
        "已收金额",
        "8000.00",
        "未收金额",
        "4500.00",
        "应收合计",
        "¥ 12500.00",
        "已收合计",
        "¥ 8000.00",
        "未收合计",
        "¥ 4500.00",
        "财务确认：____________",
    ] {
        assert!(
            text.iter().any(|value| value == expected),
            "missing: {expected}"
        );
    }
}

#[test]
fn payable_partner_statement_uses_payable_labels() {
    let mut dto = extended_dto("partner_statement", 2);
    dto["document"]["direction"] = json!("payable");
    let rendered = render_snapshot(&extended_snapshot_with_dto(
        "partner_statement",
        dto,
        a4(),
        PrintOrientation::Portrait,
    ))
    .unwrap();
    let text = rendered_text(&rendered);
    for expected in [
        "应付金额",
        "已付金额",
        "未付金额",
        "应付合计",
        "已付合计",
        "未付合计",
    ] {
        assert!(
            text.iter().any(|value| value == expected),
            "missing: {expected}"
        );
    }
    for unexpected in [
        "应收金额",
        "已收金额",
        "未收金额",
        "应收合计",
        "已收合计",
        "未收合计",
    ] {
        assert!(
            text.iter().all(|value| value != unexpected),
            "unexpected: {unexpected}"
        );
    }
}

#[test]
fn reel_compact_label_has_prominent_code_qr_and_optional_cost() {
    let hidden = render_snapshot(&extended_snapshot_with_dto(
        "reel",
        reel_dto(false),
        a5(),
        PrintOrientation::Portrait,
    ))
    .unwrap();
    assert_eq!(hidden.pages.len(), 1);
    assert_eq!(hidden.pages[0].width_mm, 148.);
    assert_eq!(hidden.pages[0].height_mm, 210.);
    assert!(hidden.pages[0].squares.len() > 100);
    assert_page_numbers(&hidden);
    let text = rendered_text(&hidden);
    for expected in [
        "缆盘标签",
        "R-202611-000888",
        "YJV-3×6+1×4",
        "交联聚乙烯绝缘聚氯乙烯护套电力电缆",
        "3×6+1×4 mm²",
        "二号成品仓",
        "2345.67 m",
        "5000.00 m",
        "L-261128-A",
        "质量：released",
        "状态：available",
        "扫码核验",
    ] {
        assert!(
            text.iter()
                .any(|value| value == expected || value.contains(expected)),
            "missing: {expected}"
        );
    }
    let code = hidden.pages[0]
        .texts
        .iter()
        .find(|text| text.text == "R-202611-000888")
        .unwrap();
    assert!(code.bold && code.size_pt >= 18.);
    for absent in ["授权成本", "12.34", "28950.00"] {
        assert!(
            !text.iter().any(|value| value.contains(absent)),
            "redacted cost leaked: {absent}"
        );
    }

    let mut service_dto = reel_dto(false);
    service_dto["reel"]["cost_value"] = json!("28950.00");
    let service_cost = render_snapshot(&extended_snapshot_with_dto(
        "reel",
        service_dto,
        a5(),
        PrintOrientation::Portrait,
    ))
    .unwrap();
    assert!(rendered_text(&service_cost)
        .iter()
        .any(|value| value == "授权成本：¥ 28950.00"));

    let shown = render_snapshot(&extended_snapshot_with_dto(
        "reel",
        reel_dto(true),
        a4(),
        PrintOrientation::Portrait,
    ))
    .unwrap();
    assert_eq!(shown.pages[0].width_mm, 210.);
    let text = rendered_text(&shown);
    assert!(text.iter().any(|value| value == "授权成本：¥ 12.34"));
    let border_width = shown.pages[0]
        .rules
        .iter()
        .map(|rule| rule.x2_mm - rule.x1_mm)
        .fold(0., f32::max);
    assert!((100. ..=120.).contains(&border_width));
}

#[test]
fn extended_templates_reject_malformed_dtos_and_tampering() {
    for document_type in [
        "goods_receipt",
        "sales_delivery",
        "transfer_order",
        "stock_count",
        "partner_statement",
    ] {
        let mut dto = extended_dto(document_type, 1);
        dto["lines"][0] = json!({});
        let snapshot =
            extended_snapshot_with_dto(document_type, dto, a4(), PrintOrientation::Portrait);
        let error = render_snapshot(&snapshot).unwrap_err().to_string();
        assert!(error.contains("第 1 行"), "{document_type}: {error}");

        let mut dto = extended_dto(document_type, 1);
        dto["document"]["document_date"] = json!("2026-02-30");
        let snapshot =
            extended_snapshot_with_dto(document_type, dto, a4(), PrintOrientation::Portrait);
        assert!(render_snapshot(&snapshot).is_err(), "{document_type}");
    }
    let mut dto = extended_dto("goods_receipt", 1);
    dto["warehouse"]["name"] = json!("");
    assert!(render_snapshot(&extended_snapshot_with_dto(
        "goods_receipt",
        dto,
        a4(),
        PrintOrientation::Portrait
    ))
    .is_err());

    let mut redacted_statement = extended_dto("partner_statement", 1);
    for line in redacted_statement["lines"].as_array_mut().unwrap() {
        for field in ["amount", "settled_amount", "outstanding"] {
            line.as_object_mut().unwrap().remove(field);
        }
    }
    redacted_statement
        .as_object_mut()
        .unwrap()
        .remove("total_amount");
    redacted_statement.as_object_mut().unwrap().remove("totals");
    let rendered = render_snapshot(&extended_snapshot_with_dto(
        "partner_statement",
        redacted_statement,
        a4(),
        PrintOrientation::Portrait,
    ))
    .unwrap();
    let text = rendered_text(&rendered);
    assert!(text.iter().any(|value| value == "SD-202610-000088"));
    for absent in [
        "应收金额",
        "已收金额",
        "未收金额",
        "12500.00",
        "8000.00",
        "4500.00",
        "应收合计",
    ] {
        assert!(
            !text.iter().any(|value| value.contains(absent)),
            "redacted statement value leaked: {absent}"
        );
    }

    let mut missing_cost_shape = reel_dto(false);
    missing_cost_shape["cost"] = json!({ "secret_cost": "999.99" });
    assert!(render_snapshot(&extended_snapshot_with_dto(
        "reel",
        missing_cost_shape,
        a5(),
        PrintOrientation::Portrait
    ))
    .is_err());

    let mut changed = extended_snapshot("transfer_order", a4(), PrintOrientation::Portrait, 1);
    changed.redacted_dto["document"]["note"] = json!("被篡改的调拨备注");
    let error = render_snapshot(&changed).unwrap_err().to_string();
    assert!(error.contains("快照"), "{error}");
}

#[test]
fn sales_quote_renders_validity_and_redacts_prices() {
    let rendered = render_snapshot(&extended_snapshot(
        "sales_quote",
        a4(),
        PrintOrientation::Portrait,
        1,
    ))
    .unwrap();
    let text = rendered_joined(&rendered);
    for expected in [
        "销售报价",
        "华东建设工程有限公司",
        "有效期至",
        "2026-12-31",
        "报价数量",
        "800",
        "单价",
        "25.50",
        "¥ 20400.00",
        "客户确认：____________",
    ] {
        assert!(text.contains(expected), "missing: {expected}");
    }
    assert_page_numbers(&rendered);

    let mut dto = extended_dto("sales_quote", 1);
    for line in dto["lines"].as_array_mut().unwrap() {
        line.as_object_mut().unwrap().remove("unit_price");
        line.as_object_mut().unwrap().remove("amount");
    }
    dto.as_object_mut().unwrap().remove("total_amount");
    let rendered = render_snapshot(&extended_snapshot_with_dto(
        "sales_quote",
        dto,
        a5(),
        PrintOrientation::Landscape,
    ))
    .unwrap();
    let text = rendered_text(&rendered);
    for absent in ["单价", "金额", "合计金额", "25.50", "20400.00"] {
        assert!(!text.iter().any(|value| value.contains(absent)));
    }
    assert_page_numbers(&rendered);
}

#[test]
fn quality_inspection_renders_reel_and_approval_evidence() {
    let rendered = render_snapshot(&extended_snapshot(
        "quality_inspection",
        a4(),
        PrintOrientation::Portrait,
        1,
    ))
    .unwrap();
    let text = rendered_joined(&rendered);
    for expected in [
        "质量检验单",
        "R-202611-005",
        "L-261132",
        "提交人",
        "审批人",
        "审批原因",
        "外观与长度复核合格",
        "原长度",
        "1000",
        "剩余长度",
        "760",
        "质量",
        "quarantined",
        "审批：________________",
    ] {
        assert!(text.contains(expected), "missing: {expected}");
    }
    assert_page_numbers(&rendered);

    let mut dto = extended_dto("quality_inspection", 1);
    for field in [
        "approved_by",
        "decided_at",
        "decision_reason",
        "scrap_disposition",
    ] {
        dto["inspection"][field] = json!(null);
    }
    dto["document"]["status"] = json!("pending_approval");
    let rendered = render_snapshot(&extended_snapshot_with_dto(
        "quality_inspection",
        dto,
        a5(),
        PrintOrientation::Landscape,
    ))
    .unwrap();
    let text = rendered_joined(&rendered);
    assert!(text.contains("pending_approval"));
    assert!(!text.contains("审批人"));
    assert!(!text.contains("外观与长度复核合格"));
    assert_page_numbers(&rendered);
}

#[test]
fn unsupported_extended_document_type_and_missing_glyphs_are_rejected() {
    let mut dto = extended_dto("goods_receipt", 1);
    dto["document_type"] = json!("future_document");
    let snapshot =
        extended_snapshot_with_dto("goods_receipt", dto, a4(), PrintOrientation::Portrait);
    let error = render_snapshot(&snapshot).unwrap_err().to_string();
    assert!(error.contains("不支持"), "{error}");

    let mut dto = extended_dto("stock_count", 1);
    dto["company"]["name"] = json!("缆擎公司\u{10ffff}");
    let snapshot = extended_snapshot_with_dto("stock_count", dto, a4(), PrintOrientation::Portrait);
    let error = render_snapshot(&snapshot).unwrap_err().to_string();
    assert!(error.contains("缺失字形"), "{error}");
}

#[test]
fn source_type_and_template_must_match_the_document() {
    let mut wrong_source = snapshot(a4(), PrintOrientation::Portrait, 1, true);
    wrong_source.document.source_type = PrintSourceType::PurchaseOrder;
    wrong_source.canonical_sha256 = String::new();
    let regenerated = prepare(
        wrong_source.document.clone(),
        wrong_source.redacted_dto.clone(),
        wrong_source.template.clone(),
        wrong_source.command.clone(),
        PrintContext {
            tenant_id: wrong_source.tenant_id,
            organization_id: wrong_source.organization_id,
            actor_user_id: wrong_source.actor_user_id,
            terminal_id: wrong_source.terminal_id.clone(),
            prepared_at: OffsetDateTime::now_utc(),
        },
    )
    .unwrap();
    let error = render_snapshot(regenerated.snapshot())
        .unwrap_err()
        .to_string();
    assert!(error.contains("来源类型"), "{error}");

    let mut wrong_template = snapshot(a4(), PrintOrientation::Portrait, 1, true);
    wrong_template.template.template_id = Uuid::from_u128(0xb0be1d1c_9a6f_4c86_8d42_b732d54c8c21);
    wrong_template.canonical_sha256 = String::new();
    let regenerated = prepare(
        wrong_template.document.clone(),
        wrong_template.redacted_dto.clone(),
        wrong_template.template.clone(),
        wrong_template.command.clone(),
        PrintContext {
            tenant_id: wrong_template.tenant_id,
            organization_id: wrong_template.organization_id,
            actor_user_id: wrong_template.actor_user_id,
            terminal_id: wrong_template.terminal_id.clone(),
            prepared_at: OffsetDateTime::now_utc(),
        },
    )
    .unwrap();
    let error = render_snapshot(regenerated.snapshot())
        .unwrap_err()
        .to_string();
    assert!(error.contains("模板"), "{error}");
}

#[test]
fn tampered_snapshot_and_unsupported_template_are_rejected() {
    let mut changed = snapshot(a4(), PrintOrientation::Portrait, 1, true);
    changed.redacted_dto["company"]["name"] = json!("被篡改的企业");
    assert!(render_snapshot(&changed).is_err());

    let mut unsupported = snapshot(a4(), PrintOrientation::Portrait, 1, true);
    unsupported.template.template_version = 2;
    unsupported.canonical_sha256 = String::new();
    let regenerated = prepare(
        unsupported.document.clone(),
        unsupported.redacted_dto.clone(),
        unsupported.template.clone(),
        unsupported.command.clone(),
        PrintContext {
            tenant_id: unsupported.tenant_id,
            organization_id: unsupported.organization_id,
            actor_user_id: unsupported.actor_user_id,
            terminal_id: unsupported.terminal_id.clone(),
            prepared_at: OffsetDateTime::now_utc(),
        },
    )
    .unwrap();
    assert!(render_snapshot(regenerated.snapshot()).is_err());
}
