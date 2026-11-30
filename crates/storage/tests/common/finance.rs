//! 财务场景：应付登记 → 部分付款 → 全额付清 → 超额拒绝 → 作废拒绝。
//! 复用采购场景形成的应付（直接建一张应付做单元级覆盖）。

use super::{d, Decimal};
use cablepilot_core::domain::finance::{
    AgingBucket, FinanceAgingQuery, FinancePaymentStatus, NewPaymentAllocation,
};
use cablepilot_core::domain::ids::new_id;
use cablepilot_core::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
use cablepilot_core::domain::quantity::Money;
use cablepilot_core::repository::Database;
use cablepilot_core::services::FinanceService;
use std::sync::Arc;
use uuid::Uuid;

pub async fn finance_lifecycle(db: Arc<dyn Database>) {
    let finance = FinanceService::new(db.clone());
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("财务测试公司")
        .await
        .unwrap();

    // 直接登记一张应付 9600。
    let payable = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "AP-TEST-001".into(),
        direction: FinanceDirection::Payable,
        partner_id: None,
        source_document_type: "goods_receipt".into(),
        source_document_id: new_id(),
        amount: Money::new(d("9600"), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_finance_document(&payable).await.unwrap();
    tx.commit().await.unwrap();

    // 1. 部分付款 4000。
    let (payment, after1) = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            payable.id,
            d("4000"),
            "bank",
            Some("第一笔".into()),
        )
        .await
        .unwrap();
    assert_eq!(after1.settled_amount.value(), d("4000"));
    assert_eq!(after1.status, FinanceStatus::PartiallySettled);
    assert_eq!(payment.amount.value(), d("4000"));

    // 2. 全额付清剩余 5600。
    let (_, after2) = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            payable.id,
            d("5600"),
            "bank",
            None,
        )
        .await
        .unwrap();
    assert_eq!(after2.status, FinanceStatus::Settled);

    // 3. 已结清单据不能再收付。
    let over = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            payable.id,
            d("100"),
            "cash",
            None,
        )
        .await;
    assert!(over.is_err(), "已结清不能继续收付");

    // 4. 超额核销拒绝：新开一张 100 的应付，付 200。
    let small = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "AP-TEST-002".into(),
        direction: FinanceDirection::Payable,
        partner_id: None,
        source_document_type: "goods_receipt".into(),
        source_document_id: new_id(),
        amount: Money::new(d("100"), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_finance_document(&small).await.unwrap();
    tx.commit().await.unwrap();
    let overpay = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            small.id,
            d("200"),
            "cash",
            None,
        )
        .await;
    assert!(overpay.is_err(), "超额核销必须拒绝");

    // 5. 非正金额拒绝。
    let zero = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            small.id,
            Decimal::ZERO,
            "cash",
            None,
        )
        .await;
    assert!(zero.is_err());

    // 6. 列表可查。
    let documents = finance
        .list_documents(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    assert_eq!(documents.len(), 2);
}

pub async fn finance_idempotency_and_concurrency(db: Arc<dyn Database>) {
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("财务幂等测试公司")
        .await
        .unwrap();
    let document = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "FIN-IDEMPOTENCY-001".into(),
        direction: FinanceDirection::Receivable,
        partner_id: None,
        source_document_type: "sales_order".into(),
        source_document_id: new_id(),
        amount: Money::new(d("100"), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_finance_document(&document).await.unwrap();
    tx.commit().await.unwrap();

    let finance = FinanceService::new(db.clone());
    let first = finance
        .record_payment_with_key(
            company.tenant_id,
            company.organization_id,
            document.id,
            d("20"),
            "bank",
            Some("重复提交测试".into()),
            "finance-replay-key",
        )
        .await
        .unwrap();
    let replay = finance
        .record_payment_with_key(
            company.tenant_id,
            company.organization_id,
            document.id,
            d("20"),
            "bank",
            Some("重复提交测试".into()),
            "finance-replay-key",
        )
        .await
        .unwrap();
    assert_eq!(first.0.id, replay.0.id);
    assert_eq!(first.1, replay.1);
    assert_eq!(replay.1.settled_amount.value(), d("20"));

    let mismatch = finance
        .record_payment_with_key(
            company.tenant_id,
            company.organization_id,
            document.id,
            d("30"),
            "bank",
            None,
            "finance-replay-key",
        )
        .await;
    assert!(mismatch.is_err(), "同一幂等键不能改写金额");

    let wrong_organization = finance
        .record_payment_with_key(
            company.tenant_id,
            new_id(),
            document.id,
            d("10"),
            "bank",
            None,
            "finance-wrong-org-key",
        )
        .await;
    assert!(wrong_organization.is_err(), "不能跨组织核销单据");

    let (same_a, same_b) = tokio::join!(
        finance.record_payment_with_key(
            company.tenant_id,
            company.organization_id,
            document.id,
            d("10"),
            "cash",
            None,
            "finance-concurrent-replay-key",
        ),
        finance.record_payment_with_key(
            company.tenant_id,
            company.organization_id,
            document.id,
            d("10"),
            "cash",
            None,
            "finance-concurrent-replay-key",
        ),
    );
    let same_a = same_a.unwrap();
    let same_b = same_b.unwrap();
    assert_eq!(same_a.0.id, same_b.0.id, "并发同一请求只能生成一笔流水");
    assert_eq!(same_a.1, same_b.1);

    let (over_a, over_b) = tokio::join!(
        finance.record_payment_with_key(
            company.tenant_id,
            company.organization_id,
            document.id,
            d("50"),
            "bank",
            None,
            "finance-concurrent-over-a",
        ),
        finance.record_payment_with_key(
            company.tenant_id,
            company.organization_id,
            document.id,
            d("50"),
            "bank",
            None,
            "finance-concurrent-over-b",
        ),
    );
    assert!(over_a.is_err() ^ over_b.is_err(), "并发核销只能成功一笔");
    let documents = finance
        .list_documents(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    let stored = documents
        .into_iter()
        .find(|item| item.id == document.id)
        .unwrap();
    assert!(stored.settled_amount.value() <= stored.amount.value());
    assert_eq!(stored.settled_amount.value(), d("80"));
}

#[allow(clippy::too_many_arguments)]
async fn insert_test_document(
    db: &Arc<dyn Database>,
    tenant_id: Uuid,
    organization_id: Uuid,
    document_no: &str,
    direction: FinanceDirection,
    partner_id: Option<Uuid>,
    amount: &str,
    status: FinanceStatus,
    due_date: Option<&str>,
) -> FinanceDocument {
    let amount = Money::new(d(amount), "amount").unwrap();
    let document = FinanceDocument {
        id: new_id(),
        tenant_id,
        organization_id,
        document_no: document_no.into(),
        direction,
        partner_id,
        source_document_type: if amount.value() < Decimal::ZERO {
            "purchase_return"
        } else {
            "sales_order"
        }
        .into(),
        source_document_id: new_id(),
        amount,
        settled_amount: Money::ZERO,
        status,
        due_date: due_date.map(str::to_string),
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_finance_document(&document).await.unwrap();
    tx.commit().await.unwrap();
    document
}

pub async fn finance_cross_document_allocation_and_reversal_contract(db: Arc<dyn Database>) {
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("跨单分配测试公司")
        .await
        .unwrap();
    let partner = cablepilot_core::services::PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "CUST-ALLOC",
            cablepilot_core::domain::partner::PartnerType::Customer,
            "跨单分配客户",
            "跨单分配客户",
            None,
            None,
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap()
        .id;
    let first = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-ALLOC-001",
        FinanceDirection::Receivable,
        Some(partner),
        "100",
        FinanceStatus::Open,
        Some("2025-01-01"),
    )
    .await;
    let second = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-ALLOC-002",
        FinanceDirection::Receivable,
        Some(partner),
        "200",
        FinanceStatus::Open,
        Some("2025-02-01"),
    )
    .await;
    let payable = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AP-ALLOC-001",
        FinanceDirection::Payable,
        None,
        "100",
        FinanceStatus::Open,
        None,
    )
    .await;
    let credit = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-CREDIT-001",
        FinanceDirection::Receivable,
        Some(partner),
        "-50",
        FinanceStatus::Open,
        None,
    )
    .await;
    let void_document = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-VOID-001",
        FinanceDirection::Receivable,
        Some(partner),
        "100",
        FinanceStatus::Void,
        None,
    )
    .await;
    let finance = FinanceService::new(db.clone());
    let allocations = vec![
        NewPaymentAllocation {
            finance_document_id: second.id,
            amount: d("70"),
        },
        NewPaymentAllocation {
            finance_document_id: first.id,
            amount: d("30"),
        },
    ];
    let actor = new_id();
    let posted = finance
        .record_allocated_payment_with_key_and_actor(
            company.tenant_id,
            company.organization_id,
            allocations.clone(),
            "bank",
            Some("跨单合并收款".into()),
            "cross-document-post",
            Some(actor),
        )
        .await
        .unwrap();
    assert_eq!(posted.payment.amount.value(), d("100"));
    assert!(posted.payment.finance_document_id.is_none());
    assert_eq!(posted.payment.status, FinancePaymentStatus::Posted);
    assert_eq!(posted.allocations.len(), 2);
    assert_eq!(posted.allocations[0].finance_document_id, first.id);
    assert_eq!(posted.documents[0].settled_amount.value(), d("30"));
    assert_eq!(posted.documents[0].status, FinanceStatus::PartiallySettled);
    assert_eq!(posted.documents[1].settled_amount.value(), d("70"));

    let replay = finance
        .record_allocated_payment_with_key(
            company.tenant_id,
            company.organization_id,
            allocations.clone(),
            "bank",
            Some("跨单合并收款".into()),
            "cross-document-post",
        )
        .await
        .unwrap();
    assert_eq!(posted, replay, "兼容非操作者重放仍返回已保存结果");

    let mut mismatch = posted.allocations.clone();
    mismatch[0].amount = Money::new(d("31"), "mismatch").unwrap();
    assert!(
        finance
            .record_allocated_payment_with_key(
                company.tenant_id,
                company.organization_id,
                mismatch
                    .into_iter()
                    .map(|line| NewPaymentAllocation {
                        finance_document_id: line.finance_document_id,
                        amount: line.amount.value(),
                    })
                    .collect(),
                "bank",
                Some("跨单合并收款".into()),
                "cross-document-post",
            )
            .await
            .is_err(),
        "同一幂等键不能改写分配"
    );

    let rejected: Vec<Vec<NewPaymentAllocation>> = vec![
        vec![],
        vec![
            NewPaymentAllocation {
                finance_document_id: first.id,
                amount: d("1"),
            },
            NewPaymentAllocation {
                finance_document_id: first.id,
                amount: d("2"),
            },
        ],
        vec![
            NewPaymentAllocation {
                finance_document_id: first.id,
                amount: d("1"),
            },
            NewPaymentAllocation {
                finance_document_id: payable.id,
                amount: d("1"),
            },
        ],
        vec![NewPaymentAllocation {
            finance_document_id: credit.id,
            amount: d("1"),
        }],
        vec![NewPaymentAllocation {
            finance_document_id: void_document.id,
            amount: d("1"),
        }],
        vec![
            NewPaymentAllocation {
                finance_document_id: first.id,
                amount: d("1"),
            },
            NewPaymentAllocation {
                finance_document_id: second.id,
                amount: d("131"),
            },
        ],
    ];
    for (index, lines) in rejected.into_iter().enumerate() {
        assert!(
            finance
                .record_allocated_payment_with_key(
                    company.tenant_id,
                    company.organization_id,
                    lines,
                    "bank",
                    None,
                    &format!("cross-document-rejected-{index}"),
                )
                .await
                .is_err(),
            "非法分配场景 {index} 必须拒绝"
        );
    }
    let after_rejections = finance
        .list_documents(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    for (id, settled) in [(first.id, "30"), (second.id, "70")] {
        let document = after_rejections.iter().find(|item| item.id == id).unwrap();
        assert_eq!(
            document.settled_amount.value(),
            d(settled),
            "失败事务必须回滚"
        );
        assert_eq!(document.version, 2);
    }
    let payments = finance
        .list_payments(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    assert_eq!(payments.len(), 1, "失败请求不能留下收付款头");
    let audits = db
        .list_audit_events(company.tenant_id, "finance_payment", posted.payment.id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].actor_user_id, Some(actor));
    assert_eq!(audits[0].action, "finance.received");
    let outbox = db
        .list_outbox_events(company.tenant_id, "finance.payment_posted")
        .await
        .unwrap();
    assert_eq!(outbox.len(), 1);

    let reversed = finance
        .reverse_payment_with_key_and_actor(
            company.tenant_id,
            company.organization_id,
            posted.payment.id,
            "客户要求整笔退款".into(),
            "cross-document-reverse",
            Some(actor),
        )
        .await
        .unwrap();
    assert_eq!(reversed.payment.amount.value(), d("100"));
    assert_eq!(reversed.payment.status, FinancePaymentStatus::Posted);
    assert_eq!(reversed.payment.reversal_of_id, Some(posted.payment.id));
    assert_eq!(reversed.payment.method, "reversal");
    assert_eq!(reversed.allocations.len(), 2);
    assert!(reversed
        .allocations
        .iter()
        .all(|line| line.amount.value() < Decimal::ZERO));
    assert!(reversed.documents.iter().all(|document| {
        document.settled_amount.value() == Decimal::ZERO && document.status == FinanceStatus::Open
    }));
    let reversed_replay = finance
        .reverse_payment_with_key(
            company.tenant_id,
            company.organization_id,
            posted.payment.id,
            "客户要求整笔退款".into(),
            "cross-document-reverse",
        )
        .await
        .unwrap();
    assert_eq!(reversed, reversed_replay);
    assert!(finance
        .reverse_payment_with_key(
            company.tenant_id,
            company.organization_id,
            posted.payment.id,
            "重复冲销".into(),
            "cross-document-reverse-again",
        )
        .await
        .is_err());
    assert!(finance
        .reverse_payment_with_key(
            company.tenant_id,
            company.organization_id,
            reversed.payment.id,
            "不能冲销冲销".into(),
            "reverse-the-reversal",
        )
        .await
        .is_err());
    let payments = finance
        .list_payments(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    assert_eq!(payments.len(), 2);
    let original = payments
        .iter()
        .find(|(payment, _)| payment.id == posted.payment.id)
        .unwrap();
    assert_eq!(original.0.status, FinancePaymentStatus::Reversed);
    assert!(original.0.reversed_at.is_some());
    let reversal = payments
        .iter()
        .find(|(payment, _)| payment.id == reversed.payment.id)
        .unwrap();
    assert_eq!(
        reversal
            .1
            .iter()
            .map(|line| line.amount.value())
            .sum::<Decimal>(),
        d("-100")
    );
    let reversal_audits = db
        .list_audit_events(company.tenant_id, "finance_payment", reversed.payment.id)
        .await
        .unwrap();
    assert_eq!(reversal_audits.len(), 1);
    assert_eq!(reversal_audits[0].action, "finance.payment_reversed");
    assert_eq!(
        db.list_outbox_events(company.tenant_id, "finance.payment_reversed")
            .await
            .unwrap()
            .len(),
        1
    );
}

pub async fn finance_cross_document_concurrency_contract(db: Arc<dyn Database>) {
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("跨单并发测试公司")
        .await
        .unwrap();
    let first = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-CONCURRENT-001",
        FinanceDirection::Receivable,
        None,
        "100",
        FinanceStatus::Open,
        None,
    )
    .await;
    let second = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-CONCURRENT-002",
        FinanceDirection::Receivable,
        None,
        "100",
        FinanceStatus::Open,
        None,
    )
    .await;
    let finance = FinanceService::new(db.clone());
    let lines = || {
        vec![
            NewPaymentAllocation {
                finance_document_id: first.id,
                amount: d("60"),
            },
            NewPaymentAllocation {
                finance_document_id: second.id,
                amount: d("60"),
            },
        ]
    };
    let (same_a, same_b) = tokio::join!(
        finance.record_allocated_payment_with_key(
            company.tenant_id,
            company.organization_id,
            lines(),
            "bank",
            None,
            "cross-concurrent-replay",
        ),
        finance.record_allocated_payment_with_key(
            company.tenant_id,
            company.organization_id,
            lines(),
            "bank",
            None,
            "cross-concurrent-replay",
        ),
    );
    let same_a = same_a.unwrap();
    let same_b = same_b.unwrap();
    assert_eq!(same_a, same_b, "并发同一跨单请求只能生成一笔流水");

    let remaining_lines = || {
        vec![
            NewPaymentAllocation {
                finance_document_id: first.id,
                amount: d("40"),
            },
            NewPaymentAllocation {
                finance_document_id: second.id,
                amount: d("40"),
            },
        ]
    };
    let (over_a, over_b) = tokio::join!(
        finance.record_allocated_payment_with_key(
            company.tenant_id,
            company.organization_id,
            remaining_lines(),
            "bank",
            None,
            "cross-concurrent-over-a",
        ),
        finance.record_allocated_payment_with_key(
            company.tenant_id,
            company.organization_id,
            remaining_lines(),
            "bank",
            None,
            "cross-concurrent-over-b",
        ),
    );
    assert!(
        over_a.is_err() ^ over_b.is_err(),
        "并发跨单超额只能成功一笔"
    );
    let documents = finance
        .list_documents(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    for id in [first.id, second.id] {
        let document = documents.iter().find(|item| item.id == id).unwrap();
        assert_eq!(document.settled_amount.value(), d("100"));
        assert_eq!(document.status, FinanceStatus::Settled);
    }
    let payments = finance
        .list_payments(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    assert_eq!(payments.len(), 2);
    assert!(payments
        .iter()
        .all(|(_, allocations)| allocations.len() == 2));
}

pub async fn finance_reversal_concurrency_and_lock_order_contract(db: Arc<dyn Database>) {
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("冲销并发与锁序测试公司")
        .await
        .unwrap();
    let mut documents = Vec::new();
    for (index, amount) in [(1, "100"), (2, "100"), (3, "100")] {
        documents.push(
            insert_test_document(
                &db,
                company.tenant_id,
                company.organization_id,
                &format!("AR-REVERSE-CONCURRENT-{index}"),
                FinanceDirection::Receivable,
                None,
                amount,
                FinanceStatus::Open,
                None,
            )
            .await,
        );
    }
    let tenant_id = company.tenant_id;
    let organization_id = company.organization_id;
    let finance = Arc::new(FinanceService::new(db.clone()));
    let payment = |allocations: Vec<NewPaymentAllocation>, key: &str| {
        let finance = finance.clone();
        let allocations = allocations.clone();
        let key = key.to_string();
        async move {
            finance
                .record_allocated_payment_with_key(
                    tenant_id,
                    organization_id,
                    allocations,
                    "bank",
                    None,
                    &key,
                )
                .await
        }
    };
    let posted = payment(
        vec![
            NewPaymentAllocation {
                finance_document_id: documents[0].id,
                amount: d("100"),
            },
            NewPaymentAllocation {
                finance_document_id: documents[1].id,
                amount: d("100"),
            },
        ],
        "reverse-concurrent-post",
    )
    .await
    .unwrap();

    let reverse = |key: &str| {
        let finance = finance.clone();
        let key = key.to_string();
        let payment_id = posted.payment.id;
        async move {
            finance
                .reverse_payment_with_key(
                    tenant_id,
                    organization_id,
                    payment_id,
                    "并发冲销".into(),
                    &key,
                )
                .await
        }
    };
    let (same_a, same_b) = tokio::join!(reverse("same-reverse-key"), reverse("same-reverse-key"));
    let same_a = same_a.unwrap();
    let same_b = same_b.unwrap();
    assert_eq!(same_a, same_b, "同键并发冲销必须返回同一结果");
    assert_eq!(same_a.payment.id, same_b.payment.id);

    // 新开一笔覆盖前两张单据的流水，验证异键并发只有一笔冲销成功。
    let overlapping = payment(
        vec![
            NewPaymentAllocation {
                finance_document_id: documents[0].id,
                amount: d("100"),
            },
            NewPaymentAllocation {
                finance_document_id: documents[1].id,
                amount: d("100"),
            },
        ],
        "reverse-concurrent-post-2",
    )
    .await
    .unwrap();
    let reverse_different = |key: &str| {
        let finance = finance.clone();
        let key = key.to_string();
        let payment_id = overlapping.payment.id;
        async move {
            finance
                .reverse_payment_with_key(
                    tenant_id,
                    organization_id,
                    payment_id,
                    "异键并发冲销".into(),
                    &key,
                )
                .await
        }
    };
    let (different_a, different_b) = tokio::join!(
        reverse_different("different-reverse-a"),
        reverse_different("different-reverse-b")
    );
    assert!(
        different_a.is_ok() ^ different_b.is_ok(),
        "异键并发冲销只能成功一笔"
    );

    // 两笔独立流水共享一张单据，并在各自单据上形成重叠锁序；实现必须按 UUID 排序。
    let mut lock_documents = Vec::new();
    for index in 1..=3 {
        lock_documents.push(
            insert_test_document(
                &db,
                tenant_id,
                organization_id,
                &format!("AR-REVERSE-LOCK-{index}"),
                FinanceDirection::Receivable,
                None,
                "100",
                FinanceStatus::Open,
                None,
            )
            .await,
        );
    }
    let left = payment(
        vec![
            NewPaymentAllocation {
                finance_document_id: lock_documents[0].id,
                amount: d("100"),
            },
            NewPaymentAllocation {
                finance_document_id: lock_documents[1].id,
                amount: d("40"),
            },
        ],
        "lock-order-post-left",
    )
    .await
    .unwrap();
    let right = payment(
        vec![
            NewPaymentAllocation {
                finance_document_id: lock_documents[2].id,
                amount: d("100"),
            },
            NewPaymentAllocation {
                finance_document_id: lock_documents[1].id,
                amount: d("40"),
            },
        ],
        "lock-order-post-right",
    )
    .await
    .unwrap();
    let reverse_payment = |payment_id: Uuid, key: &str| {
        let finance = finance.clone();
        let key = key.to_string();
        async move {
            finance
                .reverse_payment_with_key(
                    tenant_id,
                    organization_id,
                    payment_id,
                    "重叠单据反序冲销".into(),
                    &key,
                )
                .await
        }
    };
    let reversed = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(
            reverse_payment(left.payment.id, "lock-order-reverse-left"),
            reverse_payment(right.payment.id, "lock-order-reverse-right")
        )
    })
    .await
    .expect("重叠单据反序冲销不得死锁");
    assert!(reversed.0.is_ok(), "{:?}", reversed.0.as_ref().unwrap_err());
    assert!(reversed.1.is_ok(), "{:?}", reversed.1.as_ref().unwrap_err());

    let payments = finance
        .list_payments(tenant_id, organization_id)
        .await
        .unwrap();
    let reversal_count = payments
        .iter()
        .filter(|(payment, _)| payment.reversal_of_id.is_some())
        .count();
    assert_eq!(reversal_count, 4, "同键重放不能额外生成冲销流水");
    let after = finance
        .list_documents(tenant_id, organization_id)
        .await
        .unwrap();
    assert!(after.iter().all(|document| {
        document.settled_amount.value() == Decimal::ZERO && document.status == FinanceStatus::Open
    }));
}

pub async fn finance_partner_allocation_boundary_contract(db: Arc<dyn Database>) {
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("财务伙伴分配边界测试公司")
        .await
        .unwrap();
    let partners = cablepilot_core::services::PartnerService::new(db.clone());
    let partner_a = partners
        .create_partner(
            company.tenant_id,
            "CUST-BOUNDARY-A",
            cablepilot_core::domain::partner::PartnerType::Customer,
            "边界客户甲",
            "边界客户甲",
            None,
            None,
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap()
        .id;
    let partner_b = partners
        .create_partner(
            company.tenant_id,
            "CUST-BOUNDARY-B",
            cablepilot_core::domain::partner::PartnerType::Customer,
            "边界客户乙",
            "边界客户乙",
            None,
            None,
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap()
        .id;
    let mut documents = Vec::new();
    for (index, partner_id) in [Some(partner_a), Some(partner_b), None, None]
        .into_iter()
        .enumerate()
    {
        documents.push(
            insert_test_document(
                &db,
                company.tenant_id,
                company.organization_id,
                &format!("AR-PARTNER-BOUNDARY-{index}"),
                FinanceDirection::Receivable,
                partner_id,
                "100",
                FinanceStatus::Open,
                None,
            )
            .await,
        );
    }
    let finance = FinanceService::new(db);
    for (index, pair) in [[0, 1], [0, 2], [2, 0]].into_iter().enumerate() {
        let error = finance
            .record_allocated_payment_with_key(
                company.tenant_id,
                company.organization_id,
                vec![
                    NewPaymentAllocation {
                        finance_document_id: documents[pair[0]].id,
                        amount: d("10"),
                    },
                    NewPaymentAllocation {
                        finance_document_id: documents[pair[1]].id,
                        amount: d("10"),
                    },
                ],
                "bank",
                None,
                &format!("partner-boundary-rejected-{index}"),
            )
            .await;
        assert!(error.is_err(), "不同伙伴或伙伴与空伙伴不能合并分配");
    }
    assert!(finance
        .list_payments(company.tenant_id, company.organization_id)
        .await
        .unwrap()
        .is_empty());
    let posted = finance
        .record_allocated_payment_with_key(
            company.tenant_id,
            company.organization_id,
            vec![
                NewPaymentAllocation {
                    finance_document_id: documents[2].id,
                    amount: d("25"),
                },
                NewPaymentAllocation {
                    finance_document_id: documents[3].id,
                    amount: d("35"),
                },
            ],
            "bank",
            None,
            "empty-partner-boundary-posted",
        )
        .await
        .unwrap();
    assert_eq!(posted.payment.amount.value(), d("60"));
    assert_eq!(posted.allocations.len(), 2);
    assert!(posted.payment.partner_id.is_none());
}

pub async fn finance_void_timing_aging_contract(db: Arc<dyn Database>) {
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("财务作废时点测试公司")
        .await
        .unwrap();
    let now = time::OffsetDateTime::now_utc();
    let as_of = now.date() + time::Duration::days(2);
    let at_noon = |date: time::Date| {
        date.midnight().assume_offset(time::UtcOffset::UTC) + time::Duration::hours(12)
    };
    let voided_after_as_of = at_noon(as_of + time::Duration::days(1));
    let voided_before_as_of = at_noon(as_of - time::Duration::days(1));
    let voided_at_boundary = as_of
        .next_day()
        .unwrap()
        .midnight()
        .assume_offset(time::UtcOffset::UTC);
    let voided_after = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-VOID-AFTER",
        FinanceDirection::Receivable,
        None,
        "100",
        FinanceStatus::Open,
        Some("2025-01-01"),
    )
    .await;
    let voided_before = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-VOID-BEFORE",
        FinanceDirection::Receivable,
        None,
        "100",
        FinanceStatus::Open,
        Some("2025-01-01"),
    )
    .await;
    let voided_on_boundary = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-VOID-BOUNDARY",
        FinanceDirection::Receivable,
        None,
        "100",
        FinanceStatus::Open,
        Some("2025-01-01"),
    )
    .await;
    let legacy_void = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-VOID-LEGACY",
        FinanceDirection::Receivable,
        None,
        "100",
        FinanceStatus::Void,
        Some("2025-01-01"),
    )
    .await;
    let service_void = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-VOID-SERVICE",
        FinanceDirection::Receivable,
        None,
        "100",
        FinanceStatus::Open,
        Some("2025-01-01"),
    )
    .await;
    let finance = FinanceService::new(db.clone());
    let mut tx = db.begin().await.unwrap();
    tx.mark_finance_document_void(
        company.tenant_id,
        company.organization_id,
        voided_after.id,
        voided_after.version,
        voided_after_as_of,
    )
    .await
    .unwrap();
    tx.mark_finance_document_void(
        company.tenant_id,
        company.organization_id,
        voided_before.id,
        voided_before.version,
        voided_before_as_of,
    )
    .await
    .unwrap();
    tx.mark_finance_document_void(
        company.tenant_id,
        company.organization_id,
        voided_on_boundary.id,
        voided_on_boundary.version,
        voided_at_boundary,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let actor = new_id();
    let voided = finance
        .void_document(
            company.tenant_id,
            company.organization_id,
            service_void.id,
            actor,
            service_void.version,
            "  录入错误作废  ",
            "finance-void-service",
        )
        .await
        .unwrap();
    assert_eq!(voided.status, FinanceStatus::Void);
    assert_eq!(voided.version, service_void.version + 1);
    let replay = finance
        .void_document(
            company.tenant_id,
            company.organization_id,
            service_void.id,
            new_id(),
            service_void.version,
            "录入错误作废",
            "finance-void-service",
        )
        .await
        .unwrap();
    assert_eq!(
        replay, voided,
        "same key must return the saved void response"
    );
    assert!(
        finance
            .void_document(
                company.tenant_id,
                company.organization_id,
                service_void.id,
                actor,
                service_void.version,
                "不同原因",
                "finance-void-service",
            )
            .await
            .is_err(),
        "same key must not accept a different reason"
    );
    let audits = db
        .list_audit_events(company.tenant_id, "finance_document", service_void.id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].actor_user_id, Some(actor));
    assert_eq!(audits[0].action, "finance.document_voided");
    assert_eq!(audits[0].detail["reason"], "录入错误作废");
    let outbox = db
        .list_outbox_events(company.tenant_id, "finance.document_voided")
        .await
        .unwrap();
    assert_eq!(outbox.len(), 1);
    assert_eq!(
        outbox[0].payload["finance_document_id"],
        service_void.id.to_string()
    );
    assert_eq!(outbox[0].payload["reason"], "录入错误作废");

    let query = |as_of| FinanceAgingQuery {
        as_of,
        direction: None,
        partner_id: None,
        due_from: None,
        due_to: None,
        bucket: None,
    };
    let historical = finance
        .aging(company.tenant_id, company.organization_id, query(as_of))
        .await
        .unwrap();
    assert_eq!(
        historical.items.len(),
        2,
        "later void and void exactly at the exclusive boundary must remain historical"
    );
    let item = &historical.items[0];
    assert_eq!(item.document.id, voided_after.id);
    assert_eq!(item.outstanding.value(), d("100"));
    assert_eq!(item.document.status, FinanceStatus::Open);
    assert!(historical.items.iter().any(|item| {
        item.document.id == voided_on_boundary.id
            && item.outstanding.value() == d("100")
            && item.document.status == FinanceStatus::Open
    }));
    assert!(!historical
        .items
        .iter()
        .any(|item| item.document.id == voided_before.id));
    assert!(!historical
        .items
        .iter()
        .any(|item| item.document.id == legacy_void.id));

    let current = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            query(as_of + time::Duration::days(1)),
        )
        .await
        .unwrap();
    assert!(current.items.is_empty(), "current aging must exclude voids");
    assert!(finance
        .void_document(
            company.tenant_id,
            company.organization_id,
            service_void.id,
            new_id(),
            service_void.version,
            "重复作废",
            "finance-void-service-again",
        )
        .await
        .is_err());

    let ever_allocated = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-VOID-REVERSED-HISTORY",
        FinanceDirection::Receivable,
        None,
        "50",
        FinanceStatus::Open,
        None,
    )
    .await;
    let (payment, _) = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            ever_allocated.id,
            d("50"),
            "bank",
            None,
        )
        .await
        .unwrap();
    let reversed = finance
        .reverse_payment_with_key_and_actor(
            company.tenant_id,
            company.organization_id,
            payment.id,
            "测试历史分配".into(),
            "void-reversed-history",
            Some(actor),
        )
        .await
        .unwrap();
    assert_eq!(reversed.documents[0].status, FinanceStatus::Open);
    assert_eq!(reversed.documents[0].settled_amount.value(), Decimal::ZERO);
    assert!(finance
        .void_document(
            company.tenant_id,
            company.organization_id,
            ever_allocated.id,
            actor,
            reversed.documents[0].version,
            "不能抹除已分配历史",
            "void-ever-allocated",
        )
        .await
        .is_err());
    assert!(db
        .list_audit_events(company.tenant_id, "finance_document", ever_allocated.id)
        .await
        .unwrap()
        .is_empty());
}

pub async fn finance_aging_contract(db: Arc<dyn Database>) {
    let company = cablepilot_core::services::SetupService::new(db.clone())
        .create_company("财务账龄测试公司")
        .await
        .unwrap();
    let customer = cablepilot_core::services::PartnerService::new(db.clone())
        .create_partner(
            company.tenant_id,
            "CUST-AGING",
            cablepilot_core::domain::partner::PartnerType::Customer,
            "账龄测试客户",
            "账龄测试客户",
            None,
            None,
            None,
            30,
            Decimal::ZERO,
        )
        .await
        .unwrap()
        .id;
    let as_of = time::OffsetDateTime::now_utc().date();
    let cases = [
        (
            "AR-DUE-91",
            Some(as_of - time::Duration::days(91)),
            AgingBucket::Over90,
            Some(91),
        ),
        (
            "AR-DUE-90",
            Some(as_of - time::Duration::days(90)),
            AgingBucket::Days61To90,
            Some(90),
        ),
        (
            "AR-DUE-60",
            Some(as_of - time::Duration::days(60)),
            AgingBucket::Days31To60,
            Some(60),
        ),
        (
            "AR-DUE-31",
            Some(as_of - time::Duration::days(31)),
            AgingBucket::Days31To60,
            Some(31),
        ),
        (
            "AR-DUE-30",
            Some(as_of - time::Duration::days(30)),
            AgingBucket::Days1To30,
            Some(30),
        ),
        ("AR-DUE-TODAY", Some(as_of), AgingBucket::NotDue, Some(0)),
        (
            "AR-DUE-FUTURE",
            Some(as_of + time::Duration::days(1)),
            AgingBucket::NotDue,
            Some(0),
        ),
        ("AR-NO-DUE", None, AgingBucket::Undated, None),
    ];
    for (number, due_date, _, _) in cases {
        insert_test_document(
            &db,
            company.tenant_id,
            company.organization_id,
            number,
            FinanceDirection::Receivable,
            Some(customer),
            "10",
            FinanceStatus::Open,
            due_date.map(|date| date.to_string()).as_deref(),
        )
        .await;
    }
    insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AP-DUE-91",
        FinanceDirection::Payable,
        None,
        "20",
        FinanceStatus::Open,
        Some(&(as_of - time::Duration::days(91)).to_string()),
    )
    .await;
    insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-SETTLED",
        FinanceDirection::Receivable,
        Some(customer),
        "100",
        FinanceStatus::Settled,
        Some(&(as_of - time::Duration::days(91)).to_string()),
    )
    .await;
    insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-CREDIT",
        FinanceDirection::Receivable,
        Some(customer),
        "-10",
        FinanceStatus::Open,
        Some(&(as_of - time::Duration::days(91)).to_string()),
    )
    .await;
    let partial = insert_test_document(
        &db,
        company.tenant_id,
        company.organization_id,
        "AR-PARTIAL",
        FinanceDirection::Receivable,
        Some(customer),
        "100",
        FinanceStatus::Open,
        Some(&as_of.to_string()),
    )
    .await;
    let finance = FinanceService::new(db);
    finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            partial.id,
            d("90"),
            "bank",
            None,
        )
        .await
        .unwrap();
    let report = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            FinanceAgingQuery {
                as_of,
                direction: None,
                partner_id: None,
                due_from: None,
                due_to: None,
                bucket: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(report.items.len(), 11);
    assert_eq!(report.receivable_total.value(), d("190"));
    assert_eq!(report.payable_total.value(), d("20"));
    assert_eq!(report.overdue_total.value(), d("170"));
    assert_eq!(report.buckets.len(), 6);
    for (number, _, bucket, days) in cases {
        let item = report
            .items
            .iter()
            .find(|item| item.document.document_no == number)
            .unwrap();
        assert_eq!(item.bucket, bucket, "{number}");
        assert_eq!(item.days_overdue, days, "{number}");
        assert_eq!(item.outstanding.value(), d("10"));
    }
    assert_eq!(report.items.last().unwrap().bucket, AgingBucket::Undated);

    let current = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            FinanceAgingQuery {
                as_of: time::OffsetDateTime::now_utc().date(),
                direction: None,
                partner_id: Some(customer),
                due_from: None,
                due_to: None,
                bucket: None,
            },
        )
        .await
        .unwrap();
    let partial_item = current
        .items
        .iter()
        .find(|item| item.document.id == partial.id)
        .unwrap();
    assert_eq!(partial_item.outstanding.value(), d("10"));
    assert_eq!(
        partial_item.document.status,
        FinanceStatus::PartiallySettled
    );
    assert_eq!(
        current
            .items
            .iter()
            .find(|item| item.document.document_no == "AR-SETTLED")
            .unwrap()
            .outstanding
            .value(),
        d("100")
    );

    let receivable = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            FinanceAgingQuery {
                as_of,
                direction: Some(FinanceDirection::Receivable),
                partner_id: Some(customer),
                due_from: None,
                due_to: None,
                bucket: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(receivable.items.len(), 10);
    assert_eq!(receivable.payable_total.value(), Decimal::ZERO);

    let march = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            FinanceAgingQuery {
                as_of,
                direction: None,
                partner_id: None,
                due_from: Some(as_of - time::Duration::days(31)),
                due_to: Some(as_of - time::Duration::days(30)),
                bucket: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(march.items.len(), 2);
    assert!(march
        .items
        .iter()
        .all(|item| item.bucket != AgingBucket::Undated));

    let undated = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            FinanceAgingQuery {
                as_of,
                direction: None,
                partner_id: None,
                due_from: None,
                due_to: None,
                bucket: Some(AgingBucket::Undated),
            },
        )
        .await
        .unwrap();
    assert_eq!(undated.items.len(), 1);
    assert_eq!(undated.buckets[&AgingBucket::Undated].value(), d("10"));
    assert!(finance
        .aging(
            company.tenant_id,
            company.organization_id,
            FinanceAgingQuery {
                as_of,
                direction: None,
                partner_id: None,
                due_from: Some(as_of + time::Duration::days(1)),
                due_to: Some(as_of),
                bucket: None,
            },
        )
        .await
        .is_err());
}
