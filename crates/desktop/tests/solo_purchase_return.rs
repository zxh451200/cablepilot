use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::{FinanceDirection, FinanceStatus, PurchaseReturnStatus};
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_desktop::backend::{
    CreateOrderInput, CreateOrderLineInput, CreatePartnerInput, CreatePurchaseReturnInput,
    CreateReceiptInput, CreateReceiptLineInput, PostPurchaseReturnInput, PurchaseReturnAction,
    PurchaseReturnActionInput, PurchaseReturnLineInput, SoloBackend, UpdatePurchaseReturnInput,
    VoidFinanceDocumentInput, WorkspaceBackend,
};
use rust_decimal::Decimal;
use std::str::FromStr;

fn d(value: &str) -> Decimal {
    Decimal::from_str(value).unwrap()
}

#[tokio::test]
async fn solo_purchase_return_preserves_draft_lines_and_posts_credit_once() {
    let path = std::env::temp_dir().join(format!(
        "cablepilot-solo-return-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let (backend, data) = SoloBackend::open(&path).await.unwrap();
    let supplier = backend
        .create_partner(CreatePartnerInput {
            partner_code: "SUP-RETURN".into(),
            partner_type: PartnerType::Supplier,
            legal_name: "退货供应商".into(),
            display_name: "退货供应商".into(),
            phone: None,
            email: None,
            payment_term_days: 30,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let sku = backend
        .create_sku("SKU-SOLO-RETURN", "本机退货商品", true)
        .await
        .unwrap();
    let (order, order_lines) = backend
        .create_purchase_order(CreateOrderInput {
            supplier_id: supplier.id,
            lines: vec![
                CreateOrderLineInput {
                    sku_id: sku.id,
                    reel_count: 1,
                    expected_length_m: d("10"),
                    unit_cost: d("10"),
                },
                CreateOrderLineInput {
                    sku_id: sku.id,
                    reel_count: 1,
                    expected_length_m: d("20"),
                    unit_cost: d("5"),
                },
            ],
            note: None,
        })
        .await
        .unwrap();
    backend
        .confirm_purchase_order(order.id, order.version)
        .await
        .unwrap();
    let (receipt, receipt_lines) = backend
        .create_goods_receipt(CreateReceiptInput {
            purchase_order_id: Some(order.id),
            lines: vec![
                CreateReceiptLineInput {
                    purchase_order_line_id: Some(order_lines[0].id),
                    sku_id: sku.id,
                    reel_code: "R-SOLO-RETURN-A".into(),
                    lot_code: Some("LOT-SOLO-RETURN-A".into()),
                    received_length_m: d("10"),
                    cost_value: d("100"),
                    quality_status: QualityStatus::Released,
                },
                CreateReceiptLineInput {
                    purchase_order_line_id: Some(order_lines[1].id),
                    sku_id: sku.id,
                    reel_code: "R-SOLO-RETURN-B".into(),
                    lot_code: Some("LOT-SOLO-RETURN-B".into()),
                    received_length_m: d("20"),
                    cost_value: d("100"),
                    quality_status: QualityStatus::Released,
                },
            ],
            note: None,
        })
        .await
        .unwrap();
    backend.post_goods_receipt(receipt.id).await.unwrap();
    let receipts = backend.list_goods_receipts().await.unwrap();
    assert_eq!(receipts[0].0.supplier_id, Some(supplier.id));
    let stocked = backend.load().await.unwrap();
    let first_reel = stocked
        .reels
        .iter()
        .find(|reel| reel.reel_code == "R-SOLO-RETURN-A")
        .unwrap()
        .id;
    let second_reel = stocked
        .reels
        .iter()
        .find(|reel| reel.reel_code == "R-SOLO-RETURN-B")
        .unwrap()
        .id;
    let input = |first_qty| CreatePurchaseReturnInput {
        warehouse_id: data.warehouse.id,
        lines: vec![
            PurchaseReturnLineInput {
                receipt_line_id: receipt_lines[0].id,
                reel_id: Some(first_reel),
                return_qty: d(first_qty),
                reason: "多行退货编辑".into(),
            },
            PurchaseReturnLineInput {
                receipt_line_id: receipt_lines[1].id,
                reel_id: Some(second_reel),
                return_qty: d("2"),
                reason: "保留第二行".into(),
            },
        ],
        note: None,
    };
    let (draft, _) = backend.create_purchase_return(input("1")).await.unwrap();
    let (draft, updated_lines) = backend
        .update_purchase_return(UpdatePurchaseReturnInput {
            return_id: draft.id,
            lines: input("3").lines,
            note: Some("只改第一行".into()),
            expected_version: draft.version,
        })
        .await
        .unwrap();
    assert_eq!(updated_lines.len(), 2);
    assert_eq!(updated_lines[0].return_qty.value(), d("3"));
    assert_eq!(updated_lines[1].return_qty.value(), d("2"));

    backend
        .apply_purchase_return_action(PurchaseReturnActionInput {
            return_id: draft.id,
            action: PurchaseReturnAction::Submit,
            expected_version: draft.version,
        })
        .await
        .unwrap();
    let approved = backend
        .apply_purchase_return_action(PurchaseReturnActionInput {
            return_id: draft.id,
            action: PurchaseReturnAction::Approve,
            expected_version: draft.version,
        })
        .await
        .unwrap();
    assert_eq!(approved.status, PurchaseReturnStatus::Approved);
    let post = PostPurchaseReturnInput {
        return_id: draft.id,
        expected_version: approved.version,
        idempotency_key: "solo-purchase-return-post".into(),
    };
    let posted = backend.post_purchase_return(post.clone()).await.unwrap();
    let replayed = backend.post_purchase_return(post).await.unwrap();
    assert_eq!(posted.total_amount, d("40"));
    assert_eq!(replayed.total_amount, posted.total_amount);
    assert_eq!(posted.document.status, PurchaseReturnStatus::Posted);
    assert_eq!(posted.credit_note.direction, FinanceDirection::Payable);
    assert_eq!(posted.credit_note.amount.value(), d("-40"));
    assert!(backend.create_purchase_return(input("8")).await.is_err());

    let finance = backend.list_finance_documents().await.unwrap();
    let credits: Vec<_> = finance
        .iter()
        .filter(|document| {
            document.source_document_type == "purchase_return"
                && document.source_document_id == draft.id
        })
        .collect();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].amount.value(), d("-40"));
    let refreshed = backend.load().await.unwrap();
    assert_eq!(
        refreshed
            .reels
            .iter()
            .find(|reel| reel.id == first_reel)
            .unwrap()
            .remaining_length
            .value(),
        d("7")
    );
    assert_eq!(
        refreshed
            .reels
            .iter()
            .find(|reel| reel.id == second_reel)
            .unwrap()
            .remaining_length
            .value(),
        d("18")
    );
}

#[tokio::test]
async fn solo_finance_void_replays_with_local_actor_and_preserves_document() {
    let path = std::env::temp_dir().join(format!(
        "cablepilot-solo-finance-void-{}.sqlite",
        uuid::Uuid::new_v4()
    ));
    let (backend, _) = SoloBackend::open(&path).await.unwrap();
    let supplier = backend
        .create_partner(CreatePartnerInput {
            partner_code: "SUP-VOID".into(),
            partner_type: PartnerType::Supplier,
            legal_name: "作废测试供应商".into(),
            display_name: "作废测试供应商".into(),
            phone: None,
            email: None,
            payment_term_days: 30,
            credit_limit: Decimal::ZERO,
        })
        .await
        .unwrap();
    let sku = backend
        .create_sku("SKU-SOLO-VOID", "本机作废测试商品", true)
        .await
        .unwrap();
    let (order, lines) = backend
        .create_purchase_order(CreateOrderInput {
            supplier_id: supplier.id,
            lines: vec![CreateOrderLineInput {
                sku_id: sku.id,
                reel_count: 1,
                expected_length_m: d("10"),
                unit_cost: d("12"),
            }],
            note: None,
        })
        .await
        .unwrap();
    backend
        .confirm_purchase_order(order.id, order.version)
        .await
        .unwrap();
    let (receipt, _) = backend
        .create_goods_receipt(CreateReceiptInput {
            purchase_order_id: Some(order.id),
            lines: vec![CreateReceiptLineInput {
                purchase_order_line_id: Some(lines[0].id),
                sku_id: sku.id,
                reel_code: "R-SOLO-VOID".into(),
                lot_code: None,
                received_length_m: d("10"),
                cost_value: d("120"),
                quality_status: QualityStatus::Released,
            }],
            note: None,
        })
        .await
        .unwrap();
    backend.post_goods_receipt(receipt.id).await.unwrap();
    let document = backend
        .list_finance_documents()
        .await
        .unwrap()
        .into_iter()
        .find(|document| {
            document.direction == FinanceDirection::Payable
                && document.source_document_id == receipt.id
        })
        .unwrap();
    let input = VoidFinanceDocumentInput {
        document_id: document.id,
        expected_version: document.version,
        reason: "收货记录重复".into(),
        idempotency_key: "solo-finance-void".into(),
    };
    let voided = backend.void_finance_document(input.clone()).await.unwrap();
    assert_eq!(backend.void_finance_document(input).await.unwrap(), voided);
    assert_eq!(voided.status, FinanceStatus::Void);
    assert_eq!(voided.version, document.version + 1);
    assert!(backend
        .list_finance_documents()
        .await
        .unwrap()
        .iter()
        .any(|document| document.id == voided.id && document.status == FinanceStatus::Void));
}
