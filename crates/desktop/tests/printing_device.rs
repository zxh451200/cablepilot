use cablepilot_core::domain::ids::{new_id, OrganizationId, TenantId, UserId};
use cablepilot_core::domain::print::{
    prepare, PrintCommand, PrintContext, PrintDocumentRef, PrintMargins, PrintOrientation,
    PrintSourceType, PrintTemplateRef,
};
use cablepilot_desktop::printing::{
    a4, list_printers, print_rendered_to_pdf, render_snapshot, FONT_FAMILY, FONT_SHA256,
};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

#[test]
#[ignore = "submits a real Windows spooler job; set CABLEPILOT_TEST_PRINTER to run"]
fn native_windows_spooler_smoke() {
    let printer_id = std::env::var("CABLEPILOT_TEST_PRINTER")
        .expect("CABLEPILOT_TEST_PRINTER must name an installed Windows printer");
    let printer = list_printers()
        .unwrap()
        .into_iter()
        .find(|printer| printer.printer_id == printer_id)
        .unwrap_or_else(|| panic!("printer not found: {printer_id}"));
    let job = prepare(
        PrintDocumentRef {
            source_type: PrintSourceType::SalesOrder,
            source_id: new_id(),
            source_version: 1,
        },
        json!({
            "schema_version": 1,
            "document_type": "sales_order",
            "company": { "name": "缆擎线缆科技有限公司" },
            "order": {
                "id": new_id(),
                "document_no": "SO-SPOOLER-SMOKE",
                "document_date": "2026-11-28",
                "status": "confirmed",
                "version": 1,
                "note": "Windows 打印后台实机验证"
            },
            "customer": {
                "id": new_id(),
                "legal_name": "打印测试客户",
                "phone": null
            },
            "warehouse": { "code": "WH-01", "name": "一号仓" },
            "lines": [{
                "line_no": 1,
                "sku_code": "RVVP-7×0.75",
                "name": "铜芯屏蔽软电缆",
                "unit": "m",
                "ordered_qty": "125.500",
                "delivered_qty": "0"
            }]
        }),
        PrintTemplateRef {
            template_id: Uuid::from_u128(0x7d8511b4_d9a2_4b32_9d44_3fd7272db610),
            template_version: 1,
        },
        PrintCommand {
            paper: a4(),
            orientation: PrintOrientation::Portrait,
            margins: PrintMargins {
                top_mm: 12,
                right_mm: 12,
                bottom_mm: 12,
                left_mm: 12,
            },
            copies: 1,
            font_family: FONT_FAMILY.into(),
            font_sha256: FONT_SHA256.into(),
            logo_sha256: None,
        },
        PrintContext {
            tenant_id: TenantId::new_v4(),
            organization_id: OrganizationId::new_v4(),
            actor_user_id: UserId::new_v4(),
            terminal_id: "WINDOWS-SPOOLER-TEST".into(),
            prepared_at: OffsetDateTime::now_utc(),
        },
    )
    .unwrap();
    let rendered = render_snapshot(job.snapshot()).unwrap();
    let output = std::env::var_os("CABLEPILOT_TEST_PDF").map(std::path::PathBuf::from);
    if let Some(output) = output {
        std::fs::write(output, &rendered.pdf).unwrap();
    }
    let spooler_output = std::env::var_os("CABLEPILOT_TEST_SPOOLER_PDF")
        .map(std::path::PathBuf::from)
        .expect("CABLEPILOT_TEST_SPOOLER_PDF must name the native PDF output");
    print_rendered_to_pdf(&job, &rendered, &printer, &spooler_output).unwrap();
}
