//! 冻结快照的模板布局、中文 PDF 渲染与 Windows 打印设备适配。

use cablepilot_core::domain::print::{
    PrintJob, PrintOrientation, PrintPaper, PrintPrinter, PrintSnapshot,
};
use cablepilot_core::AppError;
use printpdf::{
    Color, Line, LinePoint, Mm, Op, ParsedFont, PdfDocument, PdfFontHandle, PdfPage,
    PdfSaveOptions, PdfWarnMsg, Point, Pt, Rgb, TextItem,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::OnceLock;

const FONT_BYTES: &[u8] = include_bytes!("../assets/NotoSansSC-VF.ttf");
pub const FONT_SHA256: &str = "763146584cf0710223441356b4395e279021b0806c196614377a7a0174ae074a";
pub const FONT_FAMILY: &str = "Noto Sans SC";

pub fn a4() -> PrintPaper {
    PrintPaper {
        name: "A4".into(),
        width_mm: 210,
        height_mm: 297,
    }
}

pub fn a5() -> PrintPaper {
    PrintPaper {
        name: "A5".into(),
        width_mm: 148,
        height_mm: 210,
    }
}

#[derive(Debug, Clone)]
pub struct LayoutText {
    pub x_mm: f32,
    pub y_mm: f32,
    pub text: String,
    pub size_pt: f32,
    pub bold: bool,
    pub align_right: bool,
}

#[derive(Debug, Clone)]
pub struct LayoutRule {
    pub x1_mm: f32,
    pub y1_mm: f32,
    pub x2_mm: f32,
    pub y2_mm: f32,
}

#[derive(Debug, Clone)]
pub struct LayoutPage {
    pub width_mm: f32,
    pub height_mm: f32,
    pub texts: Vec<LayoutText>,
    pub rules: Vec<LayoutRule>,
    pub squares: Vec<(f32, f32, f32)>,
}

#[derive(Debug, Clone)]
pub struct RenderedDocument {
    pub pages: Vec<LayoutPage>,
    pub pdf: Vec<u8>,
    pub sha256: String,
}

fn parsed_font() -> Result<&'static ParsedFont, AppError> {
    static FONT: OnceLock<Option<ParsedFont>> = OnceLock::new();
    FONT.get_or_init(|| {
        let mut warnings = Vec::new();
        ParsedFont::from_bytes(FONT_BYTES, 0, &mut warnings)
    })
    .as_ref()
    .ok_or_else(|| AppError::Storage("内置中文字体无法解析".into()))
}

pub fn validate_font() -> Result<(), AppError> {
    let actual = hex::encode(Sha256::digest(FONT_BYTES));
    if actual != FONT_SHA256 {
        return Err(AppError::Storage("内置打印字体哈希不匹配".into()));
    }
    parsed_font()?;
    Ok(())
}

fn page(pages: &mut [LayoutPage]) -> &mut LayoutPage {
    pages.last_mut().unwrap()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DocumentKind {
    SalesQuote,
    SalesOrder,
    PurchaseOrder,
    GoodsReceipt,
    SalesDelivery,
    TransferOrder,
    StockCount,
    PartnerStatement,
    QualityInspection,
    Reel,
}

impl DocumentKind {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "sales_quote" => Some(Self::SalesQuote),
            "sales_order" => Some(Self::SalesOrder),
            "purchase_order" => Some(Self::PurchaseOrder),
            "goods_receipt" => Some(Self::GoodsReceipt),
            "sales_delivery" => Some(Self::SalesDelivery),
            "transfer_order" => Some(Self::TransferOrder),
            "stock_count" => Some(Self::StockCount),
            "partner_statement" => Some(Self::PartnerStatement),
            "quality_inspection" => Some(Self::QualityInspection),
            "reel" => Some(Self::Reel),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::SalesQuote => "销售报价",
            Self::SalesOrder => "销售订单",
            Self::PurchaseOrder => "采购订单",
            Self::GoodsReceipt => "收货单",
            Self::SalesDelivery => "销售出库单",
            Self::TransferOrder => "调拨单",
            Self::StockCount => "盘点工作表",
            Self::PartnerStatement => "往来对账单",
            Self::QualityInspection => "质量检验单",
            Self::Reel => "缆盘标签",
        }
    }

    fn is_extended(self) -> bool {
        !matches!(self, Self::SalesOrder | Self::PurchaseOrder)
    }

    fn template_id(self) -> uuid::Uuid {
        uuid::Uuid::from_u128(match self {
            Self::SalesQuote => 0x8ac4e62f_7b19_4d86_a30d_f64b39d7c521,
            Self::SalesOrder => 0x7d8511b4_d9a2_4b32_9d44_3fd7272db610,
            Self::PurchaseOrder => 0xb0be1d1c_9a6f_4c86_8d42_b732d54c8c21,
            Self::GoodsReceipt => 0x18b4d7ca_4658_4f6a_9db1_14dcad781201,
            Self::SalesDelivery => 0x940d3e62_7c25_4f58_8a1e_bbc19816f502,
            Self::TransferOrder => 0x6c2e95a0_51f4_4cc7_b641_7f225e730903,
            Self::Reel => 0xc761a935_04d8_4b6f_8a9e_0fe343a51104,
            Self::StockCount => 0x2af8_b465_03c1_47de_a75d_81c2_c7bb_9105,
            Self::PartnerStatement => 0xe5a9134d_78d2_4c68_b6f0_12b8547ea906,
            Self::QualityInspection => 0xf27b8c15_90a6_4f2d_b1a7_5e42c3d986ab,
        })
    }
}

pub fn render_snapshot(snapshot: &PrintSnapshot) -> Result<RenderedDocument, AppError> {
    snapshot
        .verify_hash()
        .map_err(|error| AppError::Storage(error.to_string()))?;
    validate_font()?;
    if snapshot.command.font_family != FONT_FAMILY || snapshot.command.font_sha256 != FONT_SHA256 {
        return Err(AppError::Validation(
            "打印任务使用的字体资源与当前内置字体不一致".into(),
        ));
    }
    let dto = &snapshot.redacted_dto;
    let document_type = required_text(dto, "document_type", "打印快照")?;
    let kind = DocumentKind::parse(&document_type)
        .ok_or_else(|| AppError::Validation(format!("不支持的打印单据类型：{document_type}")))?;
    if snapshot.template.template_version != 1 {
        return Err(AppError::Validation(format!(
            "不支持的{}打印模板版本",
            kind.name()
        )));
    }
    if snapshot.document.source_type.as_code() != document_type {
        return Err(AppError::Validation(format!(
            "打印快照来源类型与{} DTO 不一致",
            kind.name()
        )));
    }
    if snapshot.template.template_id != kind.template_id() {
        return Err(AppError::Validation(format!(
            "打印快照模板与{}不匹配",
            kind.name()
        )));
    }
    if dto
        .get("schema_version")
        .and_then(serde_json::Value::as_i64)
        != Some(1)
    {
        return Err(AppError::Validation(format!(
            "打印快照不是受支持的{} DTO",
            kind.name()
        )));
    }
    if kind.is_extended() {
        render_extended_snapshot(snapshot, kind)
    } else {
        render_order_snapshot(snapshot, kind)
    }
}

fn validation(context: &str, field: &str, message: &str) -> AppError {
    AppError::Validation(format!("{context}的 {field} {message}"))
}

fn required_text(
    value: &serde_json::Value,
    field: &str,
    context: &str,
) -> Result<String, AppError> {
    let text = value
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| validation(context, field, "必须是非空文本"))?;
    if text.chars().any(char::is_control) {
        return Err(validation(context, field, "包含非法控制字符"));
    }
    Ok(text.to_string())
}

fn optional_text(
    value: &serde_json::Value,
    field: &str,
    context: &str,
) -> Result<Option<String>, AppError> {
    match value.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => {
            if text.chars().any(char::is_control) {
                Err(validation(context, field, "包含非法控制字符"))
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(_) => Err(validation(context, field, "必须是文本或 null")),
    }
}

fn scalar_text(value: &serde_json::Value, field: &str, context: &str) -> Result<String, AppError> {
    match value.get(field) {
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        Some(serde_json::Value::Number(number)) => Ok(number.to_string()),
        _ => Err(validation(context, field, "必须是非空文本或数字")),
    }
}

fn optional_scalar_text(
    value: &serde_json::Value,
    field: &str,
    context: &str,
) -> Result<Option<String>, AppError> {
    match value.get(field) {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => Ok(Some(text.clone())),
        Some(serde_json::Value::Number(number)) => Ok(Some(number.to_string())),
        Some(_) => Err(validation(context, field, "必须是文本、数字或 null")),
    }
}

fn require_decimal(value: &serde_json::Value, field: &str, context: &str) -> Result<(), AppError> {
    let text = scalar_text(value, field, context)?;
    if text.parse::<rust_decimal::Decimal>().is_err() {
        return Err(validation(context, field, "必须是有效数字"));
    }
    Ok(())
}

fn optional_decimal(value: &serde_json::Value, field: &str, context: &str) -> Result<(), AppError> {
    if value.get(field).is_some_and(|value| !value.is_null()) {
        require_decimal(value, field, context)?;
    }
    Ok(())
}

fn require_date(value: &serde_json::Value, field: &str, context: &str) -> Result<(), AppError> {
    let text = required_text(value, field, context)?;
    let bytes = text.as_bytes();
    let valid_shape = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit());
    if !valid_shape {
        return Err(validation(context, field, "必须是 YYYY-MM-DD 日期"));
    }
    let month = match text[5..7].parse::<u8>().unwrap_or_default() {
        1 => time::Month::January,
        2 => time::Month::February,
        3 => time::Month::March,
        4 => time::Month::April,
        5 => time::Month::May,
        6 => time::Month::June,
        7 => time::Month::July,
        8 => time::Month::August,
        9 => time::Month::September,
        10 => time::Month::October,
        11 => time::Month::November,
        12 => time::Month::December,
        _ => return Err(validation(context, field, "必须是 YYYY-MM-DD 日期")),
    };
    if time::Date::from_calendar_date(
        text[0..4].parse::<i32>().unwrap_or_default(),
        month,
        text[8..10].parse::<u8>().unwrap_or_default(),
    )
    .is_err()
    {
        return Err(validation(context, field, "必须是 YYYY-MM-DD 日期"));
    }
    Ok(())
}

fn require_object<'a>(
    parent: &'a serde_json::Value,
    field: &str,
    context: &str,
) -> Result<&'a serde_json::Value, AppError> {
    parent
        .get(field)
        .filter(|value| value.is_object())
        .ok_or_else(|| validation(context, field, "必须是对象"))
}

fn require_version(value: &serde_json::Value, context: &str) -> Result<(), AppError> {
    let valid = match value.get("version") {
        Some(serde_json::Value::Number(number)) => {
            number.as_i64().is_some_and(|version| version > 0)
        }
        Some(serde_json::Value::String(text)) => {
            text.parse::<i64>().is_ok_and(|version| version > 0)
        }
        _ => false,
    };
    if !valid {
        return Err(validation(context, "version", "必须是正整数"));
    }
    Ok(())
}

#[derive(Debug)]
struct DocumentHeader {
    document_no: String,
    document_date: String,
    status: String,
    version: String,
    note: String,
}

fn validate_header(
    document: &serde_json::Value,
    context: &str,
) -> Result<DocumentHeader, AppError> {
    required_text(document, "id", context)?;
    let document_no = required_text(document, "document_no", context)?;
    require_date(document, "document_date", context)?;
    let document_date = required_text(document, "document_date", context)?;
    let status = required_text(document, "status", context)?;
    require_version(document, context)?;
    let version = scalar_text(document, "version", context)?;
    let note = match document.get("note") {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(text)) => {
            if text
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
            {
                return Err(validation(context, "note", "包含非法控制字符"));
            }
            text.replace(['\r', '\n', '\t'], " ")
        }
        Some(_) => return Err(validation(context, "note", "必须是文本或 null")),
    };
    Ok(DocumentHeader {
        document_no,
        document_date,
        status,
        version,
        note,
    })
}

fn validate_warehouse(
    dto: &serde_json::Value,
    field: &str,
    context: &str,
) -> Result<(String, Option<String>), AppError> {
    let warehouse = require_object(dto, field, context)?;
    let name = required_text(warehouse, "name", &format!("{context}/{field}"))?;
    let code = optional_text(warehouse, "code", &format!("{context}/{field}"))?;
    Ok((name, code))
}

fn validate_partner(
    dto: &serde_json::Value,
    field: &str,
    label: &str,
    context: &str,
) -> Result<Vec<(String, String)>, AppError> {
    if dto.get(field).is_none_or(|value| value.is_null()) {
        return Ok(Vec::new());
    }
    let partner = require_object(dto, field, context)?;
    let mut rows = vec![(
        label.to_string(),
        required_text(partner, "legal_name", &format!("{context}/{field}"))?,
    )];
    for (key, title) in [
        ("code", "编号"),
        ("display_name", "简称"),
        ("phone", "电话"),
    ] {
        if let Some(value) = optional_text(partner, key, &format!("{context}/{field}"))? {
            rows.push((title.to_string(), value));
        }
    }
    Ok(rows)
}

#[derive(Debug, Clone)]
struct Column {
    label: &'static str,
    field: Option<&'static str>,
    width: f32,
    blank: bool,
}

impl Column {
    fn value(&self, line: &serde_json::Value, index: usize) -> String {
        if self.blank {
            String::new()
        } else if self.label == "行" {
            json_cell(line, "line_no").unwrap_or_else(|| (index + 1).to_string())
        } else if self.label == "名称/规格" {
            let name = json_cell(line, "name").unwrap_or_default();
            match json_cell(line, "specification").or_else(|| json_cell(line, "unit")) {
                Some(spec) if !spec.is_empty() => format!("{name} / {spec}"),
                _ => name,
            }
        } else if self.label == "盘号/批次" {
            match (json_cell(line, "reel_code"), json_cell(line, "lot_code")) {
                (Some(reel), Some(lot)) => format!("{reel} / {lot}"),
                (Some(value), None) | (None, Some(value)) => value,
                (None, None) => String::new(),
            }
        } else if self.label == "发/收数量" {
            match (
                json_cell(line, "shipped_qty"),
                json_cell(line, "received_qty"),
            ) {
                (Some(shipped), Some(received)) => format!("{shipped} / {received}"),
                (Some(value), None) | (None, Some(value)) => value,
                (None, None) => String::new(),
            }
        } else if self.label == "金额" || self.label == "成本金额" {
            json_cell(
                line,
                if self.label == "金额" {
                    "line_amount"
                } else {
                    "cost_value"
                },
            )
            .or_else(|| {
                json_cell(
                    line,
                    if self.label == "金额" {
                        "amount"
                    } else {
                        "line_amount"
                    },
                )
            })
            .unwrap_or_default()
        } else {
            self.field
                .and_then(|field| json_cell(line, field))
                .unwrap_or_default()
        }
    }
}

fn columns_for(
    kind: DocumentKind,
    width: f32,
    money: bool,
    payable: bool,
    lines: &[serde_json::Value],
) -> Result<Vec<Column>, AppError> {
    let compact = width < 150.;
    let c = |label, field, width| Column {
        label,
        field,
        width,
        blank: false,
    };
    let blank = |label, width| Column {
        label,
        field: None,
        width,
        blank: true,
    };
    let mut columns = match kind {
        DocumentKind::SalesQuote if compact => vec![
            c("行", None, 6.),
            c("编码", Some("sku_code"), 16.),
            c("名称/规格", None, width - 74.),
            c("报价数量", Some("quoted_qty"), 18.),
            c("单价", Some("unit_price"), 16.),
            c("金额", None, 18.),
        ],
        DocumentKind::SalesQuote => vec![
            c("行", None, 7.),
            c("编码", Some("sku_code"), 24.),
            c("名称", Some("name"), width - 101.),
            c("单位", Some("unit"), 12.),
            c("报价数量", Some("quoted_qty"), 20.),
            c("单价", Some("unit_price"), 18.),
            c("金额", None, 20.),
        ],
        DocumentKind::QualityInspection if compact => vec![
            c("编码", Some("sku_code"), 16.),
            c("名称/规格", None, width - 90.),
            c("盘号/批次", None, 24.),
            c("剩余长度", Some("remaining_length"), 18.),
            c("预留长度", Some("reserved_length"), 18.),
            c("质量", Some("quality_status"), 14.),
        ],
        DocumentKind::QualityInspection => vec![
            c("行", None, 7.),
            c("编码", Some("sku_code"), 24.),
            c("名称", Some("name"), width - 154.),
            c("单位", Some("unit"), 12.),
            c("盘号", Some("reel_code"), 18.),
            c("批次", Some("lot_code"), 18.),
            c("原长度", Some("original_length"), 20.),
            c("剩余长度", Some("remaining_length"), 20.),
            c("预留长度", Some("reserved_length"), 20.),
            c("质量", Some("quality_status"), 15.),
        ],
        DocumentKind::GoodsReceipt if compact => vec![
            c("行", None, 6.),
            c("编码", Some("sku_code"), 18.),
            c("名称/规格", None, width - 99.),
            c("盘号/批次", None, 25.),
            c("收货长度", Some("received_length"), 20.),
            c("收货数量", Some("received_qty"), 16.),
            c("质量", Some("quality_status"), 14.),
        ],
        DocumentKind::GoodsReceipt => vec![
            c("行", None, 7.),
            c("编码", Some("sku_code"), 24.),
            c("名称", Some("name"), width - 133.),
            c("单位", Some("unit"), 12.),
            c("盘号", Some("reel_code"), 18.),
            c("批次", Some("lot_code"), 18.),
            c("收货长度", Some("received_length"), 21.),
            c("收货数量", Some("received_qty"), 18.),
            c("质量", Some("quality_status"), 15.),
        ],
        DocumentKind::SalesDelivery if compact => vec![
            c("行", None, 6.),
            c("编码", Some("sku_code"), 18.),
            c("名称/规格", None, width - 83.),
            c("盘号/批次", None, 25.),
            c("出库数量", Some("delivered_qty"), 20.),
            c("质量", Some("quality_status"), 14.),
        ],
        DocumentKind::SalesDelivery => vec![
            c("行", None, 7.),
            c("编码", Some("sku_code"), 24.),
            c("名称", Some("name"), width - 114.),
            c("单位", Some("unit"), 12.),
            c("盘号", Some("reel_code"), 18.),
            c("批次", Some("lot_code"), 18.),
            c("出库数量", Some("delivered_qty"), 20.),
            c("质量", Some("quality_status"), 15.),
        ],
        DocumentKind::TransferOrder if compact => vec![
            c("行", None, 5.),
            c("编码", Some("sku_code"), 16.),
            c("名称/规格", None, width - 95.),
            c("盘号/批次", None, 20.),
            c("计划数量", Some("planned_qty"), 16.),
            c("发/收数量", None, 22.),
            c("差异", Some("difference"), 16.),
        ],
        DocumentKind::TransferOrder => vec![
            c("行", None, 7.),
            c("编码", Some("sku_code"), 24.),
            c("名称", Some("name"), width - 170.),
            c("单位", Some("unit"), 12.),
            c("盘号", Some("reel_code"), 18.),
            c("批次", Some("lot_code"), 18.),
            c("计划数量", Some("planned_qty"), 20.),
            c("实发数量", Some("shipped_qty"), 20.),
            c("实收数量", Some("received_qty"), 18.),
            c("差异", Some("difference"), 18.),
            c("质量", Some("quality_status"), 15.),
        ],
        DocumentKind::StockCount if compact => vec![
            c("行", None, 6.),
            c("编码", Some("sku_code"), 18.),
            c("名称/规格", None, width - 102.),
            c("盘号/批次", None, 24.),
            c("账面数量", Some("book_qty"), 20.),
            blank("实盘数量", 18.),
            blank("差异", 16.),
        ],
        DocumentKind::StockCount => vec![
            c("行", None, 7.),
            c("编码", Some("sku_code"), 24.),
            c("名称", Some("name"), width - 137.),
            c("单位", Some("unit"), 12.),
            c("盘号", Some("reel_code"), 18.),
            c("批次", Some("lot_code"), 18.),
            c("账面数量", Some("book_qty"), 20.),
            blank("实盘数量", 20.),
            blank("差异", 18.),
        ],
        DocumentKind::PartnerStatement if compact => vec![
            c("单据编号", Some("document_no"), 27.),
            c("单据日期", Some("document_date"), 20.),
            c("到期日期", Some("due_date"), 20.),
            c(
                if payable {
                    "应付金额"
                } else {
                    "应收金额"
                },
                Some("amount"),
                19.,
            ),
            c(
                if payable {
                    "已付金额"
                } else {
                    "已收金额"
                },
                Some("settled_amount"),
                19.,
            ),
            c(
                if payable {
                    "未付金额"
                } else {
                    "未收金额"
                },
                Some("outstanding"),
                19.,
            ),
        ],
        DocumentKind::PartnerStatement => vec![
            c("单据编号", Some("document_no"), 30.),
            c("单据日期", Some("document_date"), 23.),
            c("到期日期", Some("due_date"), 23.),
            c(
                if payable {
                    "应付金额"
                } else {
                    "应收金额"
                },
                Some("amount"),
                23.,
            ),
            c(
                if payable {
                    "已付金额"
                } else {
                    "已收金额"
                },
                Some("settled_amount"),
                23.,
            ),
            c(
                if payable {
                    "未付金额"
                } else {
                    "未收金额"
                },
                Some("outstanding"),
                23.,
            ),
            c("摘要", Some("note"), width - 145.),
        ],
        _ => unreachable!("order and reel templates do not use extended columns"),
    };
    if money
        && matches!(
            kind,
            DocumentKind::GoodsReceipt | DocumentKind::SalesDelivery
        )
    {
        if compact {
            // Keep A5 cost/price columns readable by folding secondary metadata.
            columns.retain(|column| column.label != "质量");
            for column in &mut columns {
                column.width = match column.label {
                    "行" => 5.,
                    "编码" => 16.,
                    "盘号/批次" => 18.,
                    "收货长度" => 18.,
                    "收货数量" | "出库数量" => 14.,
                    _ => column.width,
                };
            }
        }
        let cost = kind == DocumentKind::GoodsReceipt;
        let base_count = columns.len();
        let unit_field = if cost { "unit_cost" } else { "unit_price" };
        let amount_fields: &[&str] = if cost {
            &["cost_value", "line_amount"]
        } else {
            &["line_amount", "amount"]
        };
        if lines
            .iter()
            .any(|line| json_cell(line, unit_field).is_some())
        {
            columns.push(c(
                if cost { "单位成本" } else { "单价" },
                Some(unit_field),
                18.,
            ));
        }
        if lines.iter().any(|line| {
            amount_fields
                .iter()
                .any(|field| json_cell(line, field).is_some())
        }) {
            columns.push(c(if cost { "成本金额" } else { "金额" }, None, 20.));
        }
        let added: f32 = columns
            .iter()
            .skip(base_count)
            .map(|column| column.width)
            .sum();
        let other_width: f32 = columns
            .iter()
            .filter(|column| column.label != "名称/规格")
            .map(|column| column.width)
            .sum();
        let name = columns
            .iter_mut()
            .find(|column| column.label == "名称" || column.label == "名称/规格")
            .expect("name column");
        name.width = if compact {
            width - other_width
        } else {
            (name.width - added).max(12.)
        };
    }
    if kind == DocumentKind::SalesQuote && !money {
        columns.retain(|column| !matches!(column.label, "单价" | "金额"));
        let other_width: f32 = columns
            .iter()
            .filter(|column| column.label != "名称" && column.label != "名称/规格")
            .map(|column| column.width)
            .sum();
        if let Some(name) = columns
            .iter_mut()
            .find(|column| column.label == "名称" || column.label == "名称/规格")
        {
            name.width = width - other_width;
        }
    }
    if kind == DocumentKind::PartnerStatement && !money {
        columns.retain(|column| {
            !matches!(
                column.label,
                "应收金额" | "已收金额" | "未收金额" | "应付金额" | "已付金额" | "未付金额"
            )
        });
        let other_width: f32 = columns
            .iter()
            .filter(|column| column.label != "摘要")
            .map(|column| column.width)
            .sum();
        if let Some(note) = columns.iter_mut().find(|column| column.label == "摘要") {
            note.width = width - other_width;
        } else {
            let used: f32 = columns.iter().map(|column| column.width).sum();
            columns[0].width += width - used;
        }
    }
    let used: f32 = columns.iter().map(|column| column.width).sum();
    if used > width + 0.01 || columns.iter().any(|column| column.width < 4.) {
        return Err(AppError::Validation(
            "纸张或页距过小，无法容纳表格列".into(),
        ));
    }
    Ok(columns)
}

fn validate_extended_lines(
    dto: &serde_json::Value,
    kind: DocumentKind,
) -> Result<Vec<serde_json::Value>, AppError> {
    let context = kind.name();
    let lines = dto
        .get("lines")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| AppError::Validation(format!("{context}缺少 lines 数组")))?;
    if lines.is_empty()
        && !matches!(
            kind,
            DocumentKind::StockCount | DocumentKind::PartnerStatement
        )
    {
        return Err(AppError::Validation(format!(
            "{context}至少需要一行才能打印"
        )));
    }
    for (index, line) in lines.iter().enumerate() {
        let context = format!("{context}第 {} 行", index + 1);
        if !line.is_object() {
            return Err(validation(&context, "line", "必须是对象"));
        }
        if kind == DocumentKind::PartnerStatement {
            required_text(line, "document_no", &context)?;
            require_date(line, "document_date", &context)?;
            require_date(line, "due_date", &context)?;
            let money_fields = ["amount", "settled_amount", "outstanding"];
            let present = money_fields
                .iter()
                .filter(|field| line.get(**field).is_some_and(|value| !value.is_null()))
                .count();
            if present != 0 && present != money_fields.len() {
                return Err(validation(
                    &context,
                    "amount/settled_amount/outstanding",
                    "必须同时提供或同时脱敏",
                ));
            }
            for field in money_fields {
                optional_decimal(line, field, &context)?;
            }
            optional_text(line, "note", &context)?;
            continue;
        }
        for field in ["sku_code", "name"] {
            required_text(line, field, &context)?;
        }
        for field in [
            "unit",
            "specification",
            "reel_code",
            "lot_code",
            "quality_status",
        ] {
            optional_text(line, field, &context)?;
        }
        match kind {
            DocumentKind::SalesQuote => {
                require_decimal(line, "quoted_qty", &context)?;
                let price_fields = ["unit_price", "amount"];
                let present = price_fields
                    .iter()
                    .filter(|field| line.get(**field).is_some_and(|value| !value.is_null()))
                    .count();
                if present != 0 && present != price_fields.len() {
                    return Err(validation(
                        &context,
                        "unit_price/amount",
                        "必须同时提供或同时脱敏",
                    ));
                }
                for field in price_fields {
                    optional_decimal(line, field, &context)?;
                }
            }
            DocumentKind::QualityInspection => {
                for field in ["original_length", "remaining_length", "reserved_length"] {
                    require_decimal(line, field, &context)?;
                }
                optional_text(line, "status", &context)?;
            }
            DocumentKind::GoodsReceipt => {
                if !["received_length", "received_qty"]
                    .iter()
                    .any(|field| line.get(*field).is_some_and(|value| !value.is_null()))
                {
                    return Err(validation(
                        &context,
                        "received_length/received_qty",
                        "至少需要一个",
                    ));
                }
                for field in [
                    "received_length",
                    "received_qty",
                    "unit_cost",
                    "cost_value",
                    "line_amount",
                ] {
                    optional_decimal(line, field, &context)?;
                }
            }
            DocumentKind::SalesDelivery => {
                require_decimal(line, "delivered_qty", &context)?;
                for field in ["unit_price", "amount", "line_amount"] {
                    optional_decimal(line, field, &context)?;
                }
            }
            DocumentKind::TransferOrder => {
                require_decimal(line, "planned_qty", &context)?;
                for field in ["shipped_qty", "received_qty", "difference"] {
                    optional_decimal(line, field, &context)?;
                }
            }
            DocumentKind::StockCount => {
                require_decimal(line, "book_qty", &context)?;
                // A worksheet stays blank even if a draft contains counts.
                for field in ["counted_qty", "difference"] {
                    optional_decimal(line, field, &context)?;
                }
            }
            _ => unreachable!(),
        }
    }
    Ok(lines.clone())
}

fn authorized_cost(dto: &serde_json::Value) -> Result<Option<String>, AppError> {
    let Some(cost) = dto.get("cost").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if cost.is_string() || cost.is_number() {
        return optional_scalar_text(dto, "cost", "缆盘标签");
    }
    let cost = cost
        .as_object()
        .ok_or_else(|| validation("缆盘标签", "cost", "必须是金额或授权金额对象"))?;
    for field in ["unit_cost", "cost_value", "amount", "total_amount", "value"] {
        if let Some(value) = cost.get(field).filter(|value| !value.is_null()) {
            let text = match value {
                serde_json::Value::String(text) if !text.trim().is_empty() => text.clone(),
                serde_json::Value::Number(number) => number.to_string(),
                _ => {
                    return Err(validation(
                        "缆盘标签",
                        &format!("cost/{field}"),
                        "必须是金额",
                    ));
                }
            };
            if text.parse::<rust_decimal::Decimal>().is_err() {
                return Err(validation(
                    "缆盘标签",
                    &format!("cost/{field}"),
                    "必须是有效金额",
                ));
            }
            return Ok(Some(text));
        }
    }
    Err(validation("缆盘标签", "cost", "授权金额对象没有可打印金额"))
}

struct PageGeometry {
    width: f32,
    height: f32,
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
}

impl PageGeometry {
    fn new(snapshot: &PrintSnapshot) -> Result<Self, AppError> {
        let (width, height) = match snapshot.command.orientation {
            PrintOrientation::Portrait => (
                snapshot.command.paper.width_mm as f32,
                snapshot.command.paper.height_mm as f32,
            ),
            PrintOrientation::Landscape => (
                snapshot.command.paper.height_mm as f32,
                snapshot.command.paper.width_mm as f32,
            ),
        };
        let geometry = Self {
            width,
            height,
            left: snapshot.command.margins.left_mm as f32,
            right: width - snapshot.command.margins.right_mm as f32,
            top: snapshot.command.margins.top_mm as f32,
            bottom: height - snapshot.command.margins.bottom_mm as f32,
        };
        if geometry.right - geometry.left < 80. || geometry.bottom - geometry.top < 80. {
            return Err(AppError::Validation(
                "纸张或页距过小，无法容纳打印内容".into(),
            ));
        }
        Ok(geometry)
    }
    fn content_width(&self) -> f32 {
        self.right - self.left
    }
}

fn empty_page(geometry: &PageGeometry) -> LayoutPage {
    LayoutPage {
        width_mm: geometry.width,
        height_mm: geometry.height,
        texts: Vec::new(),
        rules: Vec::new(),
        squares: Vec::new(),
    }
}

fn push_text(
    pages: &mut [LayoutPage],
    x: f32,
    y: f32,
    text: impl Into<String>,
    size: f32,
    bold: bool,
    align_right: bool,
) {
    page(pages).texts.push(LayoutText {
        x_mm: x,
        y_mm: y,
        text: text.into(),
        size_pt: size,
        bold,
        align_right,
    });
}

fn fitted_size(font: &ParsedFont, text: &str, maximum: f32, width: f32, minimum: f32) -> f32 {
    let mut size = maximum;
    while size > minimum && text_width_mm(font, text, size) > width {
        size -= 0.5;
    }
    size.max(minimum)
}

#[allow(clippy::too_many_arguments)]
fn push_wrapped(
    pages: &mut [LayoutPage],
    _font: &ParsedFont,
    x: f32,
    y: f32,
    text: &str,
    width: f32,
    size: f32,
    bold: bool,
) -> f32 {
    let max_chars = (width / (size * 25.4 / 72. * 0.95)).max(1.) as usize;
    let lines = wrap_text(text, max_chars);
    for (index, line) in lines.iter().enumerate() {
        push_text(
            pages,
            x,
            y + index as f32 * size * 0.3528 * 1.35,
            line.clone(),
            size,
            bold,
            false,
        );
    }
    lines.len() as f32 * size * 0.3528 * 1.35
}

fn validate_glyphs(values: &[String]) -> Result<(), AppError> {
    let font = parsed_font()?;
    let missing: BTreeSet<_> = values
        .iter()
        .flat_map(|value| value.chars())
        .filter(|ch| !ch.is_whitespace() && font.lookup_glyph_index(*ch as u32).is_none())
        .collect();
    if !missing.is_empty() {
        let sample: String = missing.into_iter().take(12).collect();
        return Err(AppError::Validation(format!(
            "打印内容包含字体缺失字形：{sample}"
        )));
    }
    Ok(())
}

fn add_extended_qr(
    snapshot: &PrintSnapshot,
    pages: &mut [LayoutPage],
    geometry: &PageGeometry,
    size: f32,
) -> Result<(), AppError> {
    let qr = qrcode::QrCode::new(snapshot.canonical_sha256.as_bytes())
        .map_err(|error| AppError::Validation(format!("打印校验二维码生成失败：{error}")))?;
    let left = geometry.right - size;
    let top = geometry.bottom - size;
    let width = qr.width();
    for (row, values) in qr.into_colors().chunks(width).enumerate() {
        for (column, value) in values.iter().copied().enumerate() {
            if value == qrcode::Color::Dark {
                page(pages).squares.push((
                    left + column as f32 * size / width as f32,
                    top + row as f32 * size / width as f32,
                    size / width as f32,
                ));
            }
        }
    }
    Ok(())
}

fn finish_extended_pages(
    snapshot: &PrintSnapshot,
    pages: &mut [LayoutPage],
    geometry: &PageGeometry,
    qr_size: f32,
) -> Result<RenderedDocument, AppError> {
    let font = parsed_font()?;
    for layout in pages.iter() {
        for text in &layout.texts {
            let width = text_width_mm(font, &text.text, text.size_pt);
            let left = if text.align_right {
                text.x_mm - width
            } else {
                text.x_mm
            };
            if left < geometry.left - 0.5 || left + width > geometry.right + 0.5 {
                return Err(AppError::Validation(format!(
                    "打印文本超出页距：{}",
                    text.text
                )));
            }
            if text.y_mm < 0. || text.y_mm > layout.height_mm {
                return Err(AppError::Validation(format!(
                    "打印文本超出纸张：{}",
                    text.text
                )));
            }
        }
    }
    if qr_size > 0. {
        add_extended_qr(snapshot, pages, geometry, qr_size)?;
    }
    let count = pages.len();
    for (index, layout) in pages.iter_mut().enumerate() {
        layout.texts.push(LayoutText {
            x_mm: geometry.left,
            y_mm: geometry.height - snapshot.command.margins.bottom_mm as f32 + 3.,
            text: format!(
                "第 {} / {} 页 · 快照 {}",
                index + 1,
                count,
                &snapshot.canonical_sha256[..12]
            ),
            size_pt: 7.,
            bold: false,
            align_right: false,
        });
    }
    let pdf = render_pdf(snapshot, pages)?;
    let sha256 = hex::encode(Sha256::digest(&pdf));
    Ok(RenderedDocument {
        pages: pages.to_vec(),
        pdf,
        sha256,
    })
}

fn render_extended_snapshot(
    snapshot: &PrintSnapshot,
    kind: DocumentKind,
) -> Result<RenderedDocument, AppError> {
    if kind == DocumentKind::Reel {
        return render_reel_snapshot(snapshot);
    }
    let dto = &snapshot.redacted_dto;
    let company = required_text(
        require_object(dto, "company", kind.name())?,
        "name",
        "company",
    )?;
    let document = require_object(dto, "document", kind.name())?;
    let header = validate_header(document, "document")?;
    let mut metadata = Vec::new();
    match kind {
        DocumentKind::SalesQuote => {
            metadata.extend(validate_partner(dto, "customer", "客户", kind.name())?);
            let (name, code) = validate_warehouse(dto, "warehouse", kind.name())?;
            metadata.push((
                "仓库".into(),
                match code {
                    Some(code) => format!("{name} / {code}"),
                    None => name,
                },
            ));
            if let Some(valid_until) = optional_text(document, "valid_until", "document")? {
                require_date(document, "valid_until", "document")?;
                metadata.push(("有效期至".into(), valid_until));
            }
        }
        DocumentKind::QualityInspection => {
            let (name, code) = validate_warehouse(dto, "warehouse", kind.name())?;
            metadata.push((
                "仓库".into(),
                match code {
                    Some(code) => format!("{name} / {code}"),
                    None => name,
                },
            ));
            let reel = require_object(dto, "reel", kind.name())?;
            metadata.push(("盘号".into(), required_text(reel, "reel_code", "reel")?));
            if let Some(lot) = optional_text(reel, "lot_code", "reel")? {
                metadata.push(("批次".into(), lot));
            }
            let inspection = require_object(dto, "inspection", kind.name())?;
            metadata.push((
                "提交人".into(),
                required_text(inspection, "submitted_by", "inspection")?,
            ));
            metadata.push((
                "提交时间".into(),
                required_text(inspection, "submitted_at", "inspection")?,
            ));
            for (field, label) in [
                ("approved_by", "审批人"),
                ("decided_at", "审批时间"),
                ("decision_reason", "审批原因"),
                ("scrap_disposition", "实物处置"),
            ] {
                if let Some(value) = optional_text(inspection, field, "inspection")? {
                    metadata.push((label.into(), value));
                }
            }
        }
        DocumentKind::GoodsReceipt => {
            metadata.extend(validate_partner(dto, "supplier", "供应商", kind.name())?);
            let (name, code) = validate_warehouse(dto, "warehouse", kind.name())?;
            metadata.push((
                "仓库".into(),
                match code {
                    Some(code) => format!("{name} / {code}"),
                    None => name,
                },
            ));
        }
        DocumentKind::SalesDelivery => {
            metadata.extend(validate_partner(dto, "customer", "客户", kind.name())?);
            let (name, code) = validate_warehouse(dto, "warehouse", kind.name())?;
            metadata.push((
                "仓库".into(),
                match code {
                    Some(code) => format!("{name} / {code}"),
                    None => name,
                },
            ));
        }
        DocumentKind::TransferOrder => {
            for (field, label) in [("from_warehouse", "调出仓库"), ("to_warehouse", "调入仓库")]
            {
                let (name, code) = validate_warehouse(dto, field, kind.name())?;
                metadata.push((
                    label.into(),
                    match code {
                        Some(code) => format!("{name} / {code}"),
                        None => name,
                    },
                ));
            }
        }
        DocumentKind::StockCount => {
            let (name, code) = validate_warehouse(dto, "warehouse", kind.name())?;
            metadata.push((
                "仓库".into(),
                match code {
                    Some(code) => format!("{name} / {code}"),
                    None => name,
                },
            ));
        }
        DocumentKind::PartnerStatement => {
            metadata.extend(validate_partner(dto, "partner", "往来单位", kind.name())?)
        }
        _ => unreachable!(),
    }
    metadata.extend([
        ("单据日期".into(), header.document_date.clone()),
        ("状态".into(), header.status.clone()),
        ("版本".into(), header.version.clone()),
    ]);
    let lines = validate_extended_lines(dto, kind)?;
    if kind == DocumentKind::PartnerStatement
        && dto
            .get("totals")
            .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(validation(kind.name(), "totals", "必须是对象或 null"));
    }
    let money = lines.iter().any(|line| {
        let fields: &[&str] = match kind {
            DocumentKind::SalesQuote => &["unit_price", "amount", "line_amount"],
            DocumentKind::GoodsReceipt => &["unit_cost", "cost_value", "line_amount"],
            DocumentKind::SalesDelivery => &["unit_price", "amount", "line_amount"],
            DocumentKind::PartnerStatement => &["amount", "settled_amount", "outstanding"],
            _ => &[],
        };
        fields.iter().any(|field| json_cell(line, field).is_some())
    }) || (kind == DocumentKind::PartnerStatement
        && dto.get("totals").is_some_and(|value| value.is_object()));
    let payable = dto
        .pointer("/document/direction")
        .and_then(serde_json::Value::as_str)
        == Some("payable");
    let geometry = PageGeometry::new(snapshot)?;
    let columns = columns_for(kind, geometry.content_width(), money, payable, &lines)?;
    let total = optional_scalar_text(dto, "total_amount", kind.name())?;
    // Redacted money fields (including a leftover total) are never authorization.
    let total = if !money { None } else { total };
    if let Some(total) = &total {
        if total.parse::<rust_decimal::Decimal>().is_err() {
            return Err(validation(kind.name(), "total_amount", "必须是有效金额"));
        }
    }
    let statement_totals = if kind == DocumentKind::PartnerStatement && money {
        match dto.get("totals").filter(|value| !value.is_null()) {
            None => None,
            Some(totals) => {
                let mut values = Vec::new();
                for field in ["amount", "settled_amount", "outstanding"] {
                    require_decimal(totals, field, "totals")?;
                    values.push(scalar_text(totals, field, "totals")?);
                }
                Some((values[0].clone(), values[1].clone(), values[2].clone()))
            }
        }
    } else {
        None
    };
    let total = total.or_else(|| {
        statement_totals
            .as_ref()
            .map(|(amount, _, _)| amount.clone())
    });
    let mut all_text = vec![
        company.clone(),
        kind.name().into(),
        header.document_no.clone(),
    ];
    all_text.extend(
        metadata
            .iter()
            .flat_map(|(label, value)| [label.clone(), value.clone()]),
    );
    all_text.push(header.note.clone());
    for line in &lines {
        for column in &columns {
            let value = column.value(line, 0);
            if !value.is_empty() {
                all_text.push(value);
            }
        }
    }
    if let Some(total) = &total {
        all_text.push(total.clone());
    }
    if let Some((amount, settled, outstanding)) = &statement_totals {
        all_text.extend([amount.clone(), settled.clone(), outstanding.clone()]);
    }
    validate_glyphs(&all_text)?;

    let font = parsed_font()?;
    let mut pages = vec![empty_page(&geometry)];
    let mut y = geometry.top;
    push_text(
        &mut pages,
        geometry.left,
        y,
        company.clone(),
        fitted_size(font, &company, 11., geometry.content_width(), 7.),
        false,
        false,
    );
    y += 9.;
    push_text(
        &mut pages,
        geometry.left,
        y,
        kind.name(),
        fitted_size(font, kind.name(), 22., geometry.content_width() * 0.65, 14.),
        true,
        false,
    );
    push_text(
        &mut pages,
        geometry.right,
        y + 1.,
        header.document_no.clone(),
        fitted_size(
            font,
            &header.document_no,
            13.,
            geometry.content_width() * 0.35,
            8.,
        ),
        true,
        true,
    );
    y += 10.;
    page(&mut pages).rules.push(LayoutRule {
        x1_mm: geometry.left,
        y1_mm: y,
        x2_mm: geometry.right,
        y2_mm: y,
    });
    y += 6.;
    for (label, value) in &metadata {
        push_text(&mut pages, geometry.left, y, label.clone(), 9., true, false);
        let height = push_wrapped(
            &mut pages,
            font,
            geometry.left + 25.,
            y,
            value,
            geometry.content_width() - 25.,
            9.,
            false,
        );
        y += height.max(5.);
    }
    y += 2.;
    let table_bottom = geometry.bottom - 28.;
    if y + 16. > table_bottom {
        return Err(AppError::Validation(
            "单据抬头信息过长，无法容纳表格".into(),
        ));
    }
    let header_height = 8.;
    let labels: Vec<_> = columns
        .iter()
        .map(|column| (column.label, column.width))
        .collect();
    let mut positions = vec![geometry.left];
    for column in &columns {
        positions.push(positions.last().unwrap() + column.width);
    }
    if lines.is_empty() {
        add_table_header(
            &mut pages,
            geometry.left,
            geometry.right,
            y,
            &labels,
            &positions,
            header_height,
        );
        if kind == DocumentKind::StockCount {
            for position in &positions {
                page(&mut pages).rules.push(LayoutRule {
                    x1_mm: *position,
                    y1_mm: y,
                    x2_mm: *position,
                    y2_mm: y + header_height,
                });
            }
        }
        push_text(
            &mut pages,
            geometry.left,
            y + header_height + 5.,
            "本次生成无明细行。",
            9.,
            false,
            false,
        );
        y += header_height + 10.;
    }
    for (index, line) in lines.iter().enumerate() {
        let cells: Vec<_> = columns
            .iter()
            .map(|column| column.value(line, index))
            .collect();
        let compact = geometry.content_width() < 150.;
        let cell_size = if compact { 7.5 } else { 8. };
        let row_lines = columns
            .iter()
            .zip(&cells)
            .map(|(column, cell)| cell_lines(font, cell, column.width - 3., cell_size).len())
            .max()
            .unwrap_or(1);
        let needed = row_lines as f32 * 4.2 + 3.;
        if needed + header_height > table_bottom - geometry.top {
            return Err(AppError::Validation(format!(
                "{}第 {} 行内容过长",
                kind.name(),
                index + 1
            )));
        }
        if y + header_height + needed > table_bottom {
            pages.push(empty_page(&geometry));
            y = geometry.top;
            add_table_header(
                &mut pages,
                geometry.left,
                geometry.right,
                y,
                &labels,
                &positions,
                header_height,
            );
            if kind == DocumentKind::StockCount {
                for position in &positions {
                    page(&mut pages).rules.push(LayoutRule {
                        x1_mm: *position,
                        y1_mm: y,
                        x2_mm: *position,
                        y2_mm: y + header_height,
                    });
                }
            }
            y += header_height;
        } else if index == 0 {
            add_table_header(
                &mut pages,
                geometry.left,
                geometry.right,
                y,
                &labels,
                &positions,
                header_height,
            );
            if kind == DocumentKind::StockCount {
                for position in &positions {
                    page(&mut pages).rules.push(LayoutRule {
                        x1_mm: *position,
                        y1_mm: y,
                        x2_mm: *position,
                        y2_mm: y + header_height,
                    });
                }
            }
            y += header_height;
        }
        add_row(
            &mut pages,
            geometry.left,
            y,
            needed,
            &labels,
            &positions,
            &cells,
            row_lines,
            font,
            compact,
        );
        if kind == DocumentKind::StockCount {
            for position in &positions {
                page(&mut pages).rules.push(LayoutRule {
                    x1_mm: *position,
                    y1_mm: y,
                    x2_mm: *position,
                    y2_mm: y + needed,
                });
            }
        }
        y += needed;
    }
    if let Some(total) = total {
        if y + 14. > table_bottom {
            pages.push(empty_page(&geometry));
            y = geometry.top;
        }
        let label = match kind {
            DocumentKind::PartnerStatement => {
                if payable {
                    "应付合计"
                } else {
                    "应收合计"
                }
            }
            DocumentKind::GoodsReceipt => "合计成本",
            _ => "合计金额",
        };
        push_text(
            &mut pages,
            geometry.right - 38.,
            y + 3.,
            label,
            9.,
            true,
            false,
        );
        push_text(
            &mut pages,
            geometry.right,
            y + 3.,
            format!("¥ {total}"),
            10.,
            true,
            true,
        );
        y += 10.;
        if let Some((_, settled, outstanding)) = statement_totals {
            for (label, value) in [
                (
                    if payable {
                        "已付合计"
                    } else {
                        "已收合计"
                    },
                    settled,
                ),
                (
                    if payable {
                        "未付合计"
                    } else {
                        "未收合计"
                    },
                    outstanding,
                ),
            ] {
                if y + 14. > table_bottom {
                    pages.push(empty_page(&geometry));
                    y = geometry.top;
                }
                push_text(
                    &mut pages,
                    geometry.right - 38.,
                    y + 3.,
                    label,
                    9.,
                    true,
                    false,
                );
                push_text(
                    &mut pages,
                    geometry.right,
                    y + 3.,
                    format!("¥ {value}"),
                    10.,
                    true,
                    true,
                );
                y += 10.;
            }
        }
    }
    if !header.note.trim().is_empty() {
        let note = format!("备注：{}", header.note);
        let note_lines = wrap_count(
            &note,
            (geometry.content_width() / (8.5 * 0.3528 * 0.95)).max(1.),
        );
        let note_height = note_lines as f32 * 8.5 * 0.3528 * 1.35;
        if y + note_height > table_bottom {
            pages.push(empty_page(&geometry));
            y = geometry.top;
        }
        if y + note_height > table_bottom {
            return Err(AppError::Validation(
                "备注过长，无法在单据页面内完整打印".into(),
            ));
        }
        y += push_wrapped(
            &mut pages,
            font,
            geometry.left,
            y,
            &note,
            geometry.content_width(),
            8.5,
            false,
        ) + 2.;
    }
    let signature_columns = if geometry.content_width() < 150. {
        2
    } else {
        3
    };
    let signature_height = if signature_columns == 2 { 16. } else { 12. };
    if y + signature_height > table_bottom {
        pages.push(empty_page(&geometry));
        y = geometry.top;
    }
    let signatures: &[&str] = match kind {
        DocumentKind::SalesQuote => &[
            "制单：________________",
            "复核：________________",
            "客户确认：____________",
        ],
        DocumentKind::QualityInspection => &[
            "检验：________________",
            "审批：________________",
            "日期：________________",
        ],
        DocumentKind::GoodsReceipt => &[
            "制单：________________",
            "复核：________________",
            "供应商签收：____________",
        ],
        DocumentKind::SalesDelivery => &[
            "制单：________________",
            "复核：________________",
            "客户签收：____________",
        ],
        DocumentKind::TransferOrder => &[
            "调出：________________",
            "调入：________________",
            "复核：________________",
        ],
        DocumentKind::StockCount => &[
            "盘点人：______________",
            "复核人：______________",
            "日期：________________",
        ],
        DocumentKind::PartnerStatement => &[
            "财务确认：____________",
            "往来单位确认：________",
            "日期：________________",
        ],
        _ => unreachable!(),
    };
    for (index, signature) in signatures.iter().enumerate() {
        push_text(
            &mut pages,
            geometry.left
                + geometry.content_width() * (index % signature_columns) as f32
                    / signature_columns as f32,
            y + 10. + (index / signature_columns) as f32 * 6.,
            *signature,
            8.5,
            false,
            false,
        );
    }
    finish_extended_pages(snapshot, &mut pages, &geometry, 20.)
}

fn render_reel_snapshot(snapshot: &PrintSnapshot) -> Result<RenderedDocument, AppError> {
    let dto = &snapshot.redacted_dto;
    let company = required_text(
        require_object(dto, "company", "缆盘标签")?,
        "name",
        "company",
    )?;
    let reel = require_object(dto, "reel", "缆盘标签")?;
    required_text(reel, "id", "reel")?;
    let reel_code = required_text(reel, "reel_code", "reel")?;
    let lot_code = required_text(reel, "lot_code", "reel")?;
    require_version(reel, "reel")?;
    for field in ["original_length", "remaining_length"] {
        require_decimal(reel, field, "reel")?;
    }
    optional_decimal(reel, "reserved_length", "reel")?;
    let quality = required_text(reel, "quality_status", "reel")?;
    let status = required_text(reel, "status", "reel")?;
    let original = scalar_text(reel, "original_length", "reel")?;
    let remaining = scalar_text(reel, "remaining_length", "reel")?;
    let reserved = optional_scalar_text(reel, "reserved_length", "reel")?;
    let version = scalar_text(reel, "version", "reel")?;
    let sku = require_object(dto, "sku", "缆盘标签")?;
    let sku_code = required_text(sku, "code", "sku")?;
    let sku_name = required_text(sku, "name", "sku")?;
    let specification = optional_text(sku, "specification", "sku")?
        .or(optional_text(sku, "unit", "sku")?)
        .ok_or_else(|| validation("sku", "specification/unit", "至少需要一个"))?;
    let (warehouse, warehouse_code) = validate_warehouse(dto, "warehouse", "缆盘标签")?;
    let cost = match authorized_cost(dto)? {
        Some(cost) => Some(cost),
        None => optional_scalar_text(reel, "cost_value", "reel")?,
    };
    if let Some(cost) = &cost {
        if cost.parse::<rust_decimal::Decimal>().is_err() {
            return Err(validation("reel", "cost_value", "必须是有效金额"));
        }
    }
    validate_glyphs(&[
        company.clone(),
        "缆盘标签".into(),
        reel_code.clone(),
        sku_code.clone(),
        sku_name.clone(),
        specification.clone(),
        warehouse.clone(),
        original.clone(),
        remaining.clone(),
        quality.clone(),
        status.clone(),
        version.clone(),
        cost.clone().unwrap_or_default(),
        reserved.clone().unwrap_or_default(),
        lot_code.clone(),
        warehouse_code.clone().unwrap_or_default(),
    ])?;
    let geometry = PageGeometry::new(snapshot)?;
    let font = parsed_font()?;
    // On A4 and larger paper, print a compact centered label on the selected sheet.
    let label_width = geometry.content_width().min(120.);
    let label_height = (geometry.bottom - geometry.top).min(150.);
    let left = geometry.left + (geometry.content_width() - label_width) / 2.;
    let right = left + label_width;
    let top = geometry.top;
    let bottom = top + label_height;
    let mut pages = vec![empty_page(&geometry)];
    for (x1, y1, x2, y2) in [
        (left, top, right, top),
        (left, bottom, right, bottom),
        (left, top, left, bottom),
        (right, top, right, bottom),
    ] {
        page(&mut pages).rules.push(LayoutRule {
            x1_mm: x1,
            y1_mm: y1,
            x2_mm: x2,
            y2_mm: y2,
        });
    }
    let mut y = top + 6.;
    push_text(
        &mut pages,
        left + 6.,
        y,
        company.clone(),
        fitted_size(font, &company, 10., label_width - 12., 7.),
        false,
        false,
    );
    y += 7.;
    push_text(&mut pages, left + 6., y, "缆盘标签", 13., true, false);
    y += 9.;
    push_text(
        &mut pages,
        left + 6.,
        y,
        reel_code.clone(),
        fitted_size(font, &reel_code, 22., label_width - 12., 11.),
        true,
        false,
    );
    y += 11.;
    push_text(
        &mut pages,
        left + 6.,
        y,
        format!("SKU {sku_code}"),
        fitted_size(font, &format!("SKU {sku_code}"), 10., label_width - 12., 7.),
        true,
        false,
    );
    y += 5.;
    y += push_wrapped(
        &mut pages,
        font,
        left + 6.,
        y,
        &sku_name,
        label_width - 12.,
        9.,
        false,
    );
    y += push_wrapped(
        &mut pages,
        font,
        left + 6.,
        y,
        &format!("规格/单位：{specification}"),
        label_width - 12.,
        9.,
        false,
    ) + 1.;
    y += push_wrapped(
        &mut pages,
        font,
        left + 6.,
        y,
        &format!("仓库：{warehouse}"),
        label_width - 12.,
        9.,
        false,
    );
    y += push_wrapped(
        &mut pages,
        font,
        left + 6.,
        y,
        &format!("批次：{lot_code}"),
        label_width - 12.,
        9.,
        false,
    ) + 1.;
    push_text(&mut pages, left + 6., y, "剩余长度", 9., true, false);
    push_text(
        &mut pages,
        left + 36.,
        y - 1.,
        format!("{remaining} m"),
        fitted_size(font, &format!("{remaining} m"), 17., label_width - 42., 10.),
        true,
        false,
    );
    y += 9.;
    push_text(
        &mut pages,
        left + 6.,
        y,
        format!("原长：{original} m"),
        9.,
        false,
        false,
    );
    if let Some(reserved) = reserved {
        push_text(
            &mut pages,
            left + 58.,
            y,
            format!("预留：{reserved} m"),
            fitted_size(
                font,
                &format!("预留：{reserved} m"),
                9.,
                label_width - 64.,
                6.5,
            ),
            false,
            false,
        );
    }
    y += 5.;
    push_text(
        &mut pages,
        left + 6.,
        y,
        format!("质量：{quality}"),
        9.,
        false,
        false,
    );
    push_text(
        &mut pages,
        left + 58.,
        y,
        format!("状态：{status}"),
        fitted_size(font, &format!("状态：{status}"), 9., label_width - 64., 6.5),
        false,
        false,
    );
    y += 5.;
    push_text(
        &mut pages,
        left + 6.,
        y,
        format!("版本：{version}"),
        8.,
        false,
        false,
    );
    if let Some(code) = warehouse_code {
        push_text(
            &mut pages,
            left + 58.,
            y,
            code.clone(),
            fitted_size(font, &code, 8., label_width - 64., 6.5),
            false,
            false,
        );
    }
    y += 5.;
    if let Some(cost) = cost {
        push_text(
            &mut pages,
            left + 6.,
            y,
            format!("授权成本：¥ {cost}"),
            fitted_size(
                font,
                &format!("授权成本：¥ {cost}"),
                9.,
                label_width - 12.,
                6.5,
            ),
            true,
            false,
        );
        y += 5.;
    }
    let qr_size = 28.;
    if y > bottom - qr_size - 8. {
        return Err(AppError::Validation(
            "缆盘标签内容过长，无法保持二维码安全边距".into(),
        ));
    }
    let qr = qrcode::QrCode::new(snapshot.canonical_sha256.as_bytes())
        .map_err(|error| AppError::Validation(format!("打印校验二维码生成失败：{error}")))?;
    let qr_left = right - qr_size - 6.;
    let qr_top = bottom - qr_size - 6.;
    let width = qr.width();
    for (row, values) in qr.into_colors().chunks(width).enumerate() {
        for (column, value) in values.iter().copied().enumerate() {
            if value == qrcode::Color::Dark {
                page(&mut pages).squares.push((
                    qr_left + column as f32 * qr_size / width as f32,
                    qr_top + row as f32 * qr_size / width as f32,
                    qr_size / width as f32,
                ));
            }
        }
    }
    push_text(
        &mut pages,
        left + 6.,
        qr_top + 10.,
        "扫码核验",
        8.,
        true,
        false,
    );
    finish_extended_pages(snapshot, &mut pages, &geometry, 0.)
}

fn render_order_snapshot(
    snapshot: &PrintSnapshot,
    kind: DocumentKind,
) -> Result<RenderedDocument, AppError> {
    let document_name = kind.name();
    let dto = &snapshot.redacted_dto;
    let purchase_order = kind == DocumentKind::PurchaseOrder;
    // Accept the legacy sales `order` envelope and the common `document` envelope.
    let order_path = if purchase_order {
        if dto
            .get("document")
            .is_some_and(serde_json::Value::is_object)
        {
            "/document"
        } else {
            "/order"
        }
    } else if dto.get("order").is_some_and(serde_json::Value::is_object) {
        "/order"
    } else {
        "/document"
    };
    let text = |pointer: &str| -> Result<String, AppError> {
        dto.pointer(pointer)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_string)
            .ok_or_else(|| AppError::Validation(format!("打印快照缺少 {pointer}")))
    };
    let company = text("/company/name")?;
    let document_no = text(&format!("{order_path}/document_no"))?;
    let date = text(&format!("{order_path}/document_date"))?;
    let status = text(&format!("{order_path}/status"))?;
    let partner_label = if purchase_order {
        "供应商"
    } else {
        "客户"
    };
    let partner = text(if purchase_order {
        "/supplier/legal_name"
    } else {
        "/customer/legal_name"
    })?;
    let warehouse = text("/warehouse/name")?;
    let note = dto
        .pointer(&format!("{order_path}/note"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let lines = dto["lines"]
        .as_array()
        .ok_or_else(|| AppError::Validation("打印快照缺少订单行".into()))?;
    if lines.is_empty() {
        return Err(AppError::Validation(format!(
            "{document_name}至少需要一行才能打印"
        )));
    }
    let _header = validate_header(
        require_object(dto, order_path.trim_start_matches('/'), document_name)?,
        order_path.trim_start_matches('/'),
    )?;
    require_object(dto, "company", document_name)?;
    require_object(
        dto,
        if purchase_order {
            "supplier"
        } else {
            "customer"
        },
        document_name,
    )?;
    require_object(dto, "warehouse", document_name)?;
    for (index, line) in lines.iter().enumerate() {
        let context = format!("{document_name}第 {} 行", index + 1);
        if !line.is_object() {
            return Err(validation(&context, "line", "必须是对象"));
        }
        for field in ["sku_code", "name"] {
            required_text(line, field, &context)?;
        }
        optional_text(line, "unit", &context)?;
        if purchase_order {
            for field in ["reel_count", "expected_length", "received_reels"] {
                require_decimal(line, field, &context)?;
            }
        } else {
            require_decimal(line, "ordered_qty", &context)?;
            optional_decimal(line, "delivered_qty", &context)?;
        }
        let money_fields: &[&str] = if purchase_order {
            &["unit_cost", "line_amount"]
        } else {
            &["unit_price", "amount"]
        };
        let present = money_fields
            .iter()
            .filter(|field| line.get(**field).is_some_and(|value| !value.is_null()))
            .count();
        if present != 0 && present != money_fields.len() {
            return Err(validation(
                &context,
                "金额字段",
                "单价与金额必须同时提供或同时脱敏",
            ));
        }
        for field in money_fields {
            optional_decimal(line, field, &context)?;
        }
    }
    if dto
        .get("total_amount")
        .filter(|value| !value.is_null())
        .is_some()
    {
        require_decimal(dto, "total_amount", document_name)?;
    }

    let mut all_text = vec![
        company.clone(),
        document_no.clone(),
        date.clone(),
        status.clone(),
        partner.clone(),
        warehouse.clone(),
        note.clone(),
    ];
    let line_keys: &[&str] = if purchase_order {
        &[
            "line_no",
            "sku_code",
            "name",
            "unit",
            "reel_count",
            "expected_length",
            "received_reels",
            "unit_cost",
            "line_amount",
        ]
    } else {
        &[
            "sku_code",
            "name",
            "unit",
            "ordered_qty",
            "delivered_qty",
            "unit_price",
            "amount",
        ]
    };
    for line in lines {
        for key in line_keys {
            if let Some(value) = json_cell(line, key) {
                all_text.push(value);
            }
        }
    }
    if let Some(total) = dto.get("total_amount").and_then(serde_json::Value::as_str) {
        all_text.push(total.to_string());
    }
    let font = parsed_font()?;
    let missing: BTreeSet<_> = all_text
        .iter()
        .flat_map(|value| value.chars())
        .filter(|ch| !ch.is_whitespace() && font.lookup_glyph_index(*ch as u32).is_none())
        .collect();
    if !missing.is_empty() {
        let sample: String = missing.into_iter().take(12).collect();
        return Err(AppError::Validation(format!(
            "打印内容包含字体缺失字形：{sample}"
        )));
    }

    let (width_mm, height_mm) = match snapshot.command.orientation {
        PrintOrientation::Portrait => (
            snapshot.command.paper.width_mm as f32,
            snapshot.command.paper.height_mm as f32,
        ),
        PrintOrientation::Landscape => (
            snapshot.command.paper.height_mm as f32,
            snapshot.command.paper.width_mm as f32,
        ),
    };
    let left = snapshot.command.margins.left_mm as f32;
    let right = width_mm - snapshot.command.margins.right_mm as f32;
    let top = snapshot.command.margins.top_mm as f32;
    let bottom = height_mm - snapshot.command.margins.bottom_mm as f32;
    if right - left < 80. || bottom - top < 80. {
        return Err(AppError::Validation(
            "纸张或页距过小，无法容纳打印内容".into(),
        ));
    }
    let content_width = right - left;
    let compact = content_width < 150.;
    let columns = if purchase_order {
        if compact {
            vec![
                ("行", 7.),
                ("编码", 22.),
                ("名称", content_width - 78.),
                ("预期长度", 19.),
                ("盘数", 14.),
                ("到货盘数", 16.),
                ("单价", 15.),
                ("金额", 16.),
            ]
        } else {
            vec![
                ("行", 9.),
                ("编码", 32.),
                ("名称", content_width - 110.),
                ("单位", 14.),
                ("盘数", 17.),
                ("预期长度", 20.),
                ("到货盘数", 18.),
                ("单价", 20.),
                ("金额", 24.),
            ]
        }
    } else if compact {
        vec![
            ("行", 8.),
            ("编码", 24.),
            ("名称", content_width - 91.),
            ("数量", 18.),
            ("单价", 20.),
            ("金额", 21.),
        ]
    } else {
        vec![
            ("行", 9.),
            ("编码", 32.),
            ("名称", content_width - 131.),
            ("单位", 14.),
            ("数量", 21.),
            ("单价", 25.),
            ("金额", 30.),
        ]
    };
    let show_price = lines.iter().any(|line| {
        let fields: &[&str] = if purchase_order {
            &["unit_cost", "line_amount"]
        } else {
            &["unit_price", "amount"]
        };
        fields
            .iter()
            .all(|field| line.get(*field).is_some_and(|value| !value.is_null()))
    });
    let columns: Vec<_> = columns
        .into_iter()
        .filter(|(name, _)| show_price || !matches!(*name, "单价" | "金额"))
        .collect();
    let used: f32 = columns.iter().map(|(_, width)| *width).sum();
    let mut columns = columns;
    if let Some((_, name_width)) = columns.iter_mut().find(|(name, _)| *name == "名称") {
        *name_width += content_width - used;
    }
    let mut x_positions = vec![left];
    for (_, width) in &columns {
        x_positions.push(x_positions.last().unwrap() + width);
    }

    let mut pages = vec![LayoutPage {
        width_mm,
        height_mm,
        texts: Vec::new(),
        rules: Vec::new(),
        squares: Vec::new(),
    }];
    let mut y = top;
    page(&mut pages).texts.push(LayoutText {
        x_mm: left,
        y_mm: y,
        text: company,
        size_pt: 11.,
        bold: false,
        align_right: false,
    });
    y += 9.;
    page(&mut pages).texts.push(LayoutText {
        x_mm: left,
        y_mm: y,
        text: document_name.into(),
        size_pt: 22.,
        bold: true,
        align_right: false,
    });
    page(&mut pages).texts.push(LayoutText {
        x_mm: right,
        y_mm: y + 1.,
        text: document_no.clone(),
        size_pt: 13.,
        bold: true,
        align_right: true,
    });
    y += 10.;
    page(&mut pages).rules.push(LayoutRule {
        x1_mm: left,
        y1_mm: y,
        x2_mm: right,
        y2_mm: y,
    });
    y += 6.;
    for (label, value) in [
        (partner_label, partner),
        ("日期", date),
        ("状态", status),
        ("仓库", warehouse),
    ] {
        page(&mut pages).texts.push(LayoutText {
            x_mm: left,
            y_mm: y,
            text: label.into(),
            size_pt: 9.,
            bold: true,
            align_right: false,
        });
        page(&mut pages).texts.push(LayoutText {
            x_mm: left + 20.,
            y_mm: y,
            text: value,
            size_pt: 9.,
            bold: false,
            align_right: false,
        });
        y += 5.;
    }
    y += 2.;
    let header_height = 8.;

    for (index, line) in lines.iter().enumerate() {
        let cells: Vec<String> = columns
            .iter()
            .map(|(name, _)| match *name {
                "行" => {
                    if purchase_order {
                        json_cell(line, "line_no").unwrap_or_else(|| (index + 1).to_string())
                    } else {
                        (index + 1).to_string()
                    }
                }
                "编码" => json_cell(line, "sku_code").unwrap_or_default(),
                "名称" => json_cell(line, "name").unwrap_or_default(),
                "单位" => json_cell(line, "unit").unwrap_or_default(),
                "数量" => json_cell(line, "ordered_qty").unwrap_or_default(),
                "盘数" => json_cell(line, "reel_count").unwrap_or_default(),
                "预期长度" => json_cell(line, "expected_length").unwrap_or_default(),
                "到货盘数" => json_cell(line, "received_reels").unwrap_or_default(),
                "单价" if purchase_order => json_cell(line, "unit_cost").unwrap_or_default(),
                "金额" if purchase_order => json_cell(line, "line_amount").unwrap_or_default(),
                "单价" => json_cell(line, "unit_price").unwrap_or_default(),
                "金额" => json_cell(line, "amount").unwrap_or_default(),
                _ => String::new(),
            })
            .collect();
        let cell_size = if compact { 7.5 } else { 8. };
        let mut row_lines = 1usize;
        for (column, cell) in columns.iter().zip(&cells) {
            row_lines = row_lines.max(cell_lines(font, cell, column.1 - 3., cell_size).len());
        }
        let needed = row_lines as f32 * 4.2 + 3.;
        if y + needed > bottom - 24. {
            pages.push(LayoutPage {
                width_mm,
                height_mm,
                texts: Vec::new(),
                rules: Vec::new(),
                squares: Vec::new(),
            });
            y = top;
            add_table_header(
                &mut pages,
                left,
                right,
                y,
                &columns,
                &x_positions,
                header_height,
            );
            y += header_height;
        }
        if index == 0 {
            add_table_header(
                &mut pages,
                left,
                right,
                y,
                &columns,
                &x_positions,
                header_height,
            );
            y += header_height;
        }
        add_row(
            &mut pages,
            left,
            y,
            needed,
            &columns,
            &x_positions,
            &cells,
            row_lines,
            font,
            compact,
        );
        y += needed;
    }
    if show_price {
        if let Some(total) = dto.get("total_amount").and_then(serde_json::Value::as_str) {
            if y + 20. > bottom - 24. {
                pages.push(LayoutPage {
                    width_mm,
                    height_mm,
                    texts: Vec::new(),
                    rules: Vec::new(),
                    squares: Vec::new(),
                });
                y = top;
            }
            page(&mut pages).texts.push(LayoutText {
                x_mm: right - 35.,
                y_mm: y + 3.,
                text: "合计金额".into(),
                size_pt: 9.,
                bold: true,
                align_right: false,
            });
            page(&mut pages).texts.push(LayoutText {
                x_mm: right,
                y_mm: y + 3.,
                text: format!("¥ {total}"),
                size_pt: 10.,
                bold: true,
                align_right: true,
            });
            y += 10.;
        }
    }
    if !note.trim().is_empty() {
        if y + 12. > bottom - 24. {
            pages.push(LayoutPage {
                width_mm,
                height_mm,
                texts: Vec::new(),
                rules: Vec::new(),
                squares: Vec::new(),
            });
            y = top;
        }
        page(&mut pages).texts.push(LayoutText {
            x_mm: left,
            y_mm: y,
            text: format!("备注：{note}"),
            size_pt: 8.5,
            bold: false,
            align_right: false,
        });
        y += 7.;
    }
    if y + 28. < bottom - 20. {
        let signer = if purchase_order {
            "供应商签收：____________"
        } else {
            "客户签收：____________"
        };
        page(&mut pages).texts.push(LayoutText {
            x_mm: left,
            y_mm: y + 10.,
            text: "制单：________________".into(),
            size_pt: 9.,
            bold: false,
            align_right: false,
        });
        page(&mut pages).texts.push(LayoutText {
            x_mm: left + content_width / 2.,
            y_mm: y + 10.,
            text: "审核：________________".into(),
            size_pt: 9.,
            bold: false,
            align_right: false,
        });
        page(&mut pages).texts.push(LayoutText {
            x_mm: right,
            y_mm: y + 10.,
            text: signer.into(),
            size_pt: 9.,
            bold: false,
            align_right: true,
        });
    }
    let qr = qrcode::QrCode::new(snapshot.canonical_sha256.as_bytes())
        .map_err(|error| AppError::Validation(format!("打印校验二维码生成失败：{error}")))?;
    let qr_size = 20_f32.min(content_width * 0.18);
    let qr_left = right - qr_size;
    let qr_top = bottom - qr_size;
    let qr_width = qr.width();
    let colors = qr.into_colors();
    for (row, values) in colors.chunks(qr_width).enumerate() {
        for (column, value) in values.iter().copied().enumerate() {
            if value == qrcode::Color::Dark {
                page(&mut pages).squares.push((
                    qr_left + column as f32 * qr_size / qr_width as f32,
                    qr_top + row as f32 * qr_size / qr_width as f32,
                    qr_size / qr_width as f32,
                ));
            }
        }
    }
    let page_count = pages.len();
    for (index, layout) in pages.iter_mut().enumerate() {
        layout.texts.push(LayoutText {
            x_mm: left,
            y_mm: height_mm - snapshot.command.margins.bottom_mm as f32 + 3.,
            text: format!(
                "第 {} / {} 页 · 快照 {}",
                index + 1,
                page_count,
                &snapshot.canonical_sha256[..12]
            ),
            size_pt: 7.,
            bold: false,
            align_right: false,
        });
    }
    let pdf = render_pdf(snapshot, &pages)?;
    let sha256 = hex::encode(Sha256::digest(&pdf));
    Ok(RenderedDocument { pages, pdf, sha256 })
}

fn json_cell(line: &serde_json::Value, key: &str) -> Option<String> {
    let value = line.get(key)?;
    value
        .as_str()
        .map(str::to_string)
        .or_else(|| value.as_number().map(serde_json::Number::to_string))
}

fn add_table_header(
    pages: &mut [LayoutPage],
    left: f32,
    right: f32,
    y: f32,
    columns: &[(&str, f32)],
    positions: &[f32],
    height: f32,
) {
    let page = pages.last_mut().unwrap();
    page.rules.push(LayoutRule {
        x1_mm: left,
        y1_mm: y,
        x2_mm: right,
        y2_mm: y,
    });
    page.rules.push(LayoutRule {
        x1_mm: left,
        y1_mm: y + height,
        x2_mm: right,
        y2_mm: y + height,
    });
    for (index, (name, _)) in columns.iter().enumerate() {
        page.texts.push(LayoutText {
            x_mm: positions[index] + 1.5,
            y_mm: y + 5.,
            text: (*name).into(),
            size_pt: 8.,
            bold: true,
            align_right: false,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn add_row(
    pages: &mut [LayoutPage],
    left: f32,
    y: f32,
    height: f32,
    columns: &[(&str, f32)],
    positions: &[f32],
    cells: &[String],
    line_count: usize,
    font: &ParsedFont,
    compact: bool,
) {
    let page = pages.last_mut().unwrap();
    page.rules.push(LayoutRule {
        x1_mm: left,
        y1_mm: y + height,
        x2_mm: *positions.last().unwrap(),
        y2_mm: y + height,
    });
    let size_pt = if compact { 7.5 } else { 8. };
    for (index, (column, cell)) in columns.iter().zip(cells).enumerate() {
        let lines = cell_lines(font, cell, column.1 - 3., size_pt);
        for (line_index, line) in lines.iter().take(line_count).enumerate() {
            page.texts.push(LayoutText {
                x_mm: positions[index] + 1.5,
                y_mm: y + 4.5 + line_index as f32 * 4.2,
                text: line.clone(),
                size_pt,
                bold: false,
                align_right: false,
            });
        }
    }
}

fn cell_lines(font: &ParsedFont, text: &str, width_mm: f32, size_pt: f32) -> Vec<String> {
    let width_mm = width_mm.max(1.);
    if text_width_mm(font, text, size_pt) <= width_mm {
        return vec![text.to_string()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        let candidate = format!("{current}{ch}");
        if !current.is_empty() && text_width_mm(font, &candidate, size_pt) > width_mm {
            lines.push(std::mem::take(&mut current));
        }
        current.push(ch);
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn wrap_count(text: &str, max_chars: f32) -> usize {
    wrap_text(text, max_chars.max(1.) as usize).len()
}

fn wrap_text(text: &str, max_chars: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut width = 0usize;
    for ch in text.chars() {
        let units = if ch.is_ascii() { 1 } else { 2 };
        if width + units > max_chars && !current.is_empty() {
            lines.push(std::mem::take(&mut current));
            width = 0;
        }
        current.push(ch);
        width += units;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn text_width_mm(font: &ParsedFont, text: &str, size_pt: f32) -> f32 {
    let units = font.units_per_em.max(1) as f32;
    let em_width: f32 = text
        .chars()
        .filter_map(|ch| font.lookup_glyph_index(ch as u32))
        .filter_map(|glyph| font.get_glyph_width(glyph))
        .map(|width| width as f32 / units)
        .sum();
    em_width * size_pt * 25.4 / 72.
}

fn render_pdf(snapshot: &PrintSnapshot, pages: &[LayoutPage]) -> Result<Vec<u8>, AppError> {
    let font = parsed_font()?;
    let title = snapshot
        .redacted_dto
        .pointer("/order/document_no")
        .or_else(|| snapshot.redacted_dto.pointer("/document/document_no"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("打印单据");
    let mut document = PdfDocument::new(title);
    let font_id = document.add_font(font);
    let mut pdf_pages = Vec::with_capacity(pages.len());
    let dark = Color::Rgb(Rgb {
        r: 0.08,
        g: 0.10,
        b: 0.13,
        icc_profile: None,
    });
    for layout in pages {
        let mut ops = vec![
            Op::SetFillColor { col: dark.clone() },
            Op::SetOutlineColor { col: dark.clone() },
            Op::SetOutlineThickness { pt: Pt(0.25) },
        ];
        for rule in &layout.rules {
            ops.push(Op::DrawLine {
                line: Line {
                    points: vec![
                        LinePoint {
                            p: Point::new(Mm(rule.x1_mm), Mm(layout.height_mm - rule.y1_mm)),
                            bezier: false,
                        },
                        LinePoint {
                            p: Point::new(Mm(rule.x2_mm), Mm(layout.height_mm - rule.y2_mm)),
                            bezier: false,
                        },
                    ],
                    is_closed: false,
                },
            });
        }
        for (x, y, size) in &layout.squares {
            ops.push(Op::DrawRectangle {
                rectangle: printpdf::Rect {
                    x: Mm(*x).into(),
                    y: Mm(layout.height_mm - y - size).into(),
                    width: Mm(*size).into(),
                    height: Mm(*size).into(),
                    mode: Some(printpdf::PaintMode::Fill),
                    winding_order: Some(printpdf::WindingOrder::NonZero),
                },
            });
        }
        for text in &layout.texts {
            let width = text_width_mm(font, &text.text, text.size_pt);
            let x = if text.align_right {
                text.x_mm - width
            } else {
                text.x_mm
            };
            if x < 0. || x + width > layout.width_mm + 0.5 {
                return Err(AppError::Validation(format!(
                    "打印文本超出纸张：{}",
                    text.text
                )));
            }
            // PDF Td is relative to the current line matrix; isolate each text run.
            ops.push(Op::StartTextSection);
            ops.push(Op::SetFont {
                font: PdfFontHandle::External(font_id.clone()),
                size: Pt(text.size_pt),
            });
            ops.push(Op::SetTextCursor {
                pos: Point::new(
                    Mm(x),
                    Mm(layout.height_mm - text.y_mm - text.size_pt * 0.35),
                ),
            });
            ops.push(Op::ShowText {
                items: vec![TextItem::Text(text.text.clone())],
            });
            ops.push(Op::EndTextSection);
        }
        pdf_pages.push(PdfPage::new(Mm(layout.width_mm), Mm(layout.height_mm), ops));
    }
    let mut warnings: Vec<PdfWarnMsg> = Vec::new();
    let pdf = document
        .with_pages(pdf_pages)
        .save(&PdfSaveOptions::default(), &mut warnings);
    Ok(pdf)
}

#[cfg(windows)]
mod windows_device {
    use super::*;
    use cablepilot_core::domain::print::{PrintCommand, PrintOrientation};
    use std::path::{Path, PathBuf};
    use windows_sys::Win32::Foundation::{
        LocalFree, ERROR_INSUFFICIENT_BUFFER, FALSE, HLOCAL, SIZE,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        AddFontResourceExW, CreateDCW, CreateFontW, CreatePen, DeleteDC, DeleteObject,
        GetDeviceCaps, GetTextExtentPoint32W, MoveToEx, RemoveFontResourceExW, SelectObject,
        SetBkMode, SetMapMode, SetTextColor, TextOutW, DEVMODEW, DEVMODEW_0, DMORIENT_LANDSCAPE,
        DMPAPER_A4, DMPAPER_A5, DM_COPIES, DM_ORIENTATION, DM_PAPERSIZE, FR_PRIVATE, FW_BOLD,
        FW_NORMAL, HORZRES, LOGPIXELSX, LOGPIXELSY, MM_TEXT, PHYSICALOFFSETX, PHYSICALOFFSETY,
        PS_SOLID, TRANSPARENT, VERTRES,
    };
    use windows_sys::Win32::Graphics::Printing::{
        EnumPrintersW, GetDefaultPrinterW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL,
        PRINTER_ENUM_NETWORK, PRINTER_INFO_2W,
    };
    use windows_sys::Win32::Storage::Xps::{EndDoc, EndPage, StartDocW, StartPage, DOCINFOW};
    use windows_sys::Win32::System::Memory::{LocalAlloc, LMEM_FIXED};

    fn wide(value: &str) -> Vec<u16> {
        value.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn read_wide(pointer: *mut u16) -> Result<String, AppError> {
        if pointer.is_null() {
            return Ok(String::new());
        }
        let mut len = 0usize;
        unsafe {
            while *pointer.add(len) != 0 && len < 32768 {
                len += 1;
            }
            Ok(String::from_utf16_lossy(std::slice::from_raw_parts(
                pointer, len,
            )))
        }
    }

    struct PrinterBuffer(*mut u8);

    impl Drop for PrinterBuffer {
        fn drop(&mut self) {
            unsafe {
                LocalFree(self.0 as HLOCAL);
            }
        }
    }

    pub fn list_printers() -> Result<Vec<PrintPrinter>, AppError> {
        let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS | PRINTER_ENUM_NETWORK;
        let mut needed = 0u32;
        unsafe {
            if EnumPrintersW(
                flags,
                std::ptr::null(),
                2,
                std::ptr::null_mut(),
                0,
                &mut needed,
                &mut 0,
            ) == FALSE
                && windows_sys::Win32::Foundation::GetLastError() != ERROR_INSUFFICIENT_BUFFER
            {
                return Err(AppError::Storage(format!(
                    "枚举打印机失败：{}",
                    windows_sys::Win32::Foundation::GetLastError()
                )));
            }
            if needed == 0 {
                return Ok(Vec::new());
            }
            let buffer = PrinterBuffer(LocalAlloc(LMEM_FIXED, needed as usize) as *mut u8);
            if buffer.0.is_null() {
                return Err(AppError::Storage("分配打印机列表内存失败".into()));
            }
            let mut returned = 0u32;
            if EnumPrintersW(
                flags,
                std::ptr::null(),
                2,
                buffer.0,
                needed,
                &mut needed,
                &mut returned,
            ) == FALSE
            {
                return Err(AppError::Storage(format!(
                    "读取打印机列表失败：{}",
                    windows_sys::Win32::Foundation::GetLastError()
                )));
            }
            let base = buffer.0 as *const PRINTER_INFO_2W;
            let mut printers = Vec::with_capacity(returned as usize);
            for index in 0..returned as usize {
                let info = &*base.add(index);
                let printer_id = read_wide(info.pPrinterName)?;
                let driver_name = read_wide(info.pDriverName)?;
                if !printer_id.is_empty() && !driver_name.is_empty() {
                    printers.push(PrintPrinter {
                        printer_id,
                        driver_name,
                    });
                }
            }
            printers.sort_by(|a, b| a.printer_id.cmp(&b.printer_id));
            printers.dedup_by(|a, b| a.printer_id == b.printer_id);
            Ok(printers)
        }
    }

    pub fn default_printer() -> Result<Option<PrintPrinter>, AppError> {
        let mut size = 0u32;
        unsafe {
            GetDefaultPrinterW(std::ptr::null_mut(), &mut size);
            if size == 0 {
                return Ok(None);
            }
            let mut buffer = vec![0u16; size as usize];
            if GetDefaultPrinterW(buffer.as_mut_ptr(), &mut size) == FALSE {
                return Ok(None);
            }
            let length = buffer
                .iter()
                .position(|value| *value == 0)
                .unwrap_or(size as usize);
            let name = String::from_utf16_lossy(&buffer[..length]);
            Ok(list_printers()?
                .into_iter()
                .find(|printer| printer.printer_id == name))
        }
    }

    struct FontRegistration {
        path: PathBuf,
    }

    impl FontRegistration {
        fn install() -> Result<Option<Self>, AppError> {
            validate_font()?;
            let path = std::env::temp_dir()
                .join(format!("CablePilot-NotoSansSC-{}.ttf", std::process::id()));
            std::fs::write(&path, FONT_BYTES)
                .map_err(|error| AppError::Storage(format!("写入打印字体失败：{error}")))?;
            let name = wide(&path.to_string_lossy());
            let added = unsafe { AddFontResourceExW(name.as_ptr(), FR_PRIVATE, std::ptr::null()) };
            if added == 0 {
                let _ = std::fs::remove_file(&path);
                return Err(AppError::Storage("注册私有中文字体失败".into()));
            }
            Ok(Some(Self { path }))
        }
    }

    impl Drop for FontRegistration {
        fn drop(&mut self) {
            let name = wide(&self.path.to_string_lossy());
            unsafe {
                RemoveFontResourceExW(name.as_ptr(), FR_PRIVATE, std::ptr::null());
            }
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn devmode(printer: &PrintPrinter, command: &PrintCommand) -> Result<DEVMODEW, AppError> {
        let mut dm = unsafe {
            let mut value: DEVMODEW = std::mem::zeroed();
            value.dmSpecVersion = 0x0401;
            value.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            value
        };
        let name = wide(&printer.printer_id);
        let length = name.len().saturating_sub(1).min(31);
        dm.dmDeviceName[..length].copy_from_slice(&name[..length]);
        dm.dmFields = DM_ORIENTATION | DM_PAPERSIZE | DM_COPIES;
        dm.Anonymous1 = DEVMODEW_0 {
            Anonymous1: windows_sys::Win32::Graphics::Gdi::DEVMODEW_0_0 {
                dmOrientation: if command.orientation == PrintOrientation::Landscape {
                    DMORIENT_LANDSCAPE as i16
                } else {
                    1
                },
                dmPaperSize: if command.paper.width_mm == 148 {
                    DMPAPER_A5 as i16
                } else {
                    DMPAPER_A4 as i16
                },
                dmPaperLength: 0,
                dmPaperWidth: 0,
                dmScale: 100,
                dmCopies: command.copies as i16,
                dmDefaultSource: 0,
                dmPrintQuality: 0,
            },
        };
        Ok(dm)
    }

    fn print_rendered_impl(
        job: &PrintJob,
        rendered: &RenderedDocument,
        printer: &PrintPrinter,
        output: Option<&Path>,
    ) -> Result<(), AppError> {
        let command = job.command();
        let output = output.map(|path| wide(&path.to_string_lossy()));
        let _font = FontRegistration::install()?;
        let driver = wide(&printer.driver_name);
        let device = wide(&printer.printer_id);
        let dm = devmode(printer, command)?;
        unsafe {
            let hdc = CreateDCW(driver.as_ptr(), device.as_ptr(), std::ptr::null(), &dm);
            if hdc == 0 {
                return Err(AppError::Storage(format!(
                    "连接打印机失败：{}",
                    windows_sys::Win32::Foundation::GetLastError()
                )));
            }
            struct Dc(isize);
            impl Drop for Dc {
                fn drop(&mut self) {
                    unsafe {
                        DeleteDC(self.0 as _);
                    }
                }
            }
            let _dc = Dc(hdc);
            SetMapMode(hdc, MM_TEXT);
            SetBkMode(hdc, TRANSPARENT as i32);
            SetTextColor(hdc, 0x00151422);
            let dpi_x = GetDeviceCaps(hdc, LOGPIXELSX as i32).max(1);
            let dpi_y = GetDeviceCaps(hdc, LOGPIXELSY as i32).max(1);
            let device_width = GetDeviceCaps(hdc, HORZRES as i32);
            let device_height = GetDeviceCaps(hdc, VERTRES as i32);
            let offset_x = GetDeviceCaps(hdc, PHYSICALOFFSETX as i32);
            let offset_y = GetDeviceCaps(hdc, PHYSICALOFFSETY as i32);
            let title = wide(&format!(
                "CablePilot {}",
                job.snapshot()
                    .redacted_dto
                    .pointer("/order/document_no")
                    .or_else(|| job.snapshot().redacted_dto.pointer("/document/document_no"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("打印任务")
            ));
            let info = DOCINFOW {
                cbSize: std::mem::size_of::<DOCINFOW>() as i32,
                lpszDocName: title.as_ptr(),
                lpszOutput: output
                    .as_ref()
                    .map_or(std::ptr::null(), |value| value.as_ptr()),
                lpszDatatype: std::ptr::null(),
                fwType: 0,
            };
            let document_id = StartDocW(hdc, &info);
            if document_id <= 0 {
                return Err(AppError::Storage(format!(
                    "创建打印文档失败：{}",
                    windows_sys::Win32::Foundation::GetLastError()
                )));
            }
            let result = (|| -> Result<(), AppError> {
                for page in &rendered.pages {
                    let expected_width = (page.width_mm / 25.4 * dpi_x as f32).round() as i32;
                    let expected_height = (page.height_mm / 25.4 * dpi_y as f32).round() as i32;
                    if device_width + offset_x < expected_width
                        || device_height + offset_y < expected_height
                    {
                        return Err(AppError::Validation("打印机不支持所选纸张尺寸".into()));
                    }
                    if StartPage(hdc) <= 0 {
                        return Err(AppError::Storage("开始打印页失败".into()));
                    }
                    for rule in &page.rules {
                        let pen = CreatePen(PS_SOLID, 1, 0x00151422);
                        if pen == 0 {
                            return Err(AppError::Storage("创建打印线条失败".into()));
                        }
                        let old = SelectObject(hdc, pen);
                        let x1 = (rule.x1_mm / 25.4 * dpi_x as f32).round() as i32;
                        let y1 = (rule.y1_mm / 25.4 * dpi_y as f32).round() as i32;
                        let x2 = (rule.x2_mm / 25.4 * dpi_x as f32).round() as i32;
                        let y2 = (rule.y2_mm / 25.4 * dpi_y as f32).round() as i32;
                        MoveToEx(hdc, x1, y1, std::ptr::null_mut());
                        windows_sys::Win32::Graphics::Gdi::LineTo(hdc, x2, y2);
                        SelectObject(hdc, old);
                        DeleteObject(pen);
                    }
                    for (x, y, size) in &page.squares {
                        windows_sys::Win32::Graphics::Gdi::Rectangle(
                            hdc,
                            (x / 25.4 * dpi_x as f32).round() as i32,
                            (y / 25.4 * dpi_y as f32).round() as i32,
                            ((x + size) / 25.4 * dpi_x as f32).round() as i32,
                            ((y + size) / 25.4 * dpi_y as f32).round() as i32,
                        );
                    }
                    let face = wide(FONT_FAMILY);
                    let mut normal = None;
                    let mut bold = None;
                    for text in &page.texts {
                        let height = -((text.size_pt / 72. * dpi_y as f32).round() as i32).max(7);
                        let slot = if text.bold { &mut bold } else { &mut normal };
                        if slot.is_none() {
                            let font = CreateFontW(
                                height,
                                0,
                                0,
                                0,
                                if text.bold {
                                    FW_BOLD as i32
                                } else {
                                    FW_NORMAL as i32
                                },
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                                0,
                                face.as_ptr(),
                            );
                            if font == 0 {
                                return Err(AppError::Storage("创建打印字体失败".into()));
                            }
                            *slot = Some(font);
                        }
                        let old = SelectObject(hdc, slot.unwrap());
                        let value = wide(&text.text);
                        let mut extent = SIZE { cx: 0, cy: 0 };
                        if GetTextExtentPoint32W(
                            hdc,
                            value.as_ptr(),
                            value.len().saturating_sub(1) as i32,
                            &mut extent,
                        ) == FALSE
                        {
                            SelectObject(hdc, old);
                            return Err(AppError::Storage("测量打印文本失败".into()));
                        }
                        let width = extent.cx;
                        let x = (text.x_mm / 25.4 * dpi_x as f32).round() as i32
                            - if text.align_right { width } else { 0 };
                        let y = (text.y_mm / 25.4 * dpi_y as f32).round() as i32;
                        if TextOutW(
                            hdc,
                            x,
                            y,
                            value.as_ptr(),
                            value.len().saturating_sub(1) as i32,
                        ) == FALSE
                        {
                            SelectObject(hdc, old);
                            return Err(AppError::Storage("向打印后台写入文本失败".into()));
                        }
                        SelectObject(hdc, old);
                    }
                    if let Some(font) = normal {
                        DeleteObject(font);
                    }
                    if let Some(font) = bold {
                        DeleteObject(font);
                    }
                    if EndPage(hdc) <= 0 {
                        return Err(AppError::Storage("结束打印页失败".into()));
                    }
                }
                Ok(())
            })();
            let end = EndDoc(hdc);
            if result.is_ok() && end <= 0 {
                return Err(AppError::Storage("提交打印后台失败".into()));
            }
            result
        }
    }

    pub fn print_rendered(
        job: &PrintJob,
        rendered: &RenderedDocument,
        printer: &PrintPrinter,
    ) -> Result<(), AppError> {
        print_rendered_impl(job, rendered, printer, None)
    }

    pub fn print_rendered_to_pdf(
        job: &PrintJob,
        rendered: &RenderedDocument,
        printer: &PrintPrinter,
        output: &Path,
    ) -> Result<(), AppError> {
        if !printer
            .printer_id
            .eq_ignore_ascii_case("Microsoft Print to PDF")
        {
            return Err(AppError::Validation(
                "指定 PDF 输出仅支持 Microsoft Print to PDF".into(),
            ));
        }
        if !output.is_absolute() || output.exists() {
            return Err(AppError::Validation(
                "PDF 输出必须是不存在的绝对路径".into(),
            ));
        }
        print_rendered_impl(job, rendered, printer, Some(output))
    }
}

#[cfg(windows)]
pub use windows_device::{default_printer, list_printers, print_rendered, print_rendered_to_pdf};

#[cfg(not(windows))]
pub fn list_printers() -> Result<Vec<PrintPrinter>, AppError> {
    Err(AppError::Validation("系统打印仅支持 Windows".into()))
}

#[cfg(not(windows))]
pub fn default_printer() -> Result<Option<PrintPrinter>, AppError> {
    Ok(None)
}

#[cfg(not(windows))]
pub fn print_rendered(
    _job: &PrintJob,
    _rendered: &RenderedDocument,
    _printer: &PrintPrinter,
) -> Result<(), AppError> {
    Err(AppError::Validation("系统打印仅支持 Windows".into()))
}

#[cfg(not(windows))]
pub fn print_rendered_to_pdf(
    _job: &PrintJob,
    _rendered: &RenderedDocument,
    _printer: &PrintPrinter,
    _output: &std::path::Path,
) -> Result<(), AppError> {
    Err(AppError::Validation("系统打印仅支持 Windows".into()))
}
