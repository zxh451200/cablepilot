# ADR 0002 — Business 客户端与 WorkspaceBackend 抽象

日期：2026-11-23（2026-11-29 补充手机入库 companion）
状态：已接受

## 背景

桌面端此前只在 Solo（本机 SQLite）模式下可用；Business 模式显示静态"待实现"页。
主规格要求 Business 通过 Axum 服务访问 PostgreSQL，且普通用户不感知数据库品牌。
需要决定桌面端如何同时支持两种数据来源。

## 决策

### 1. 引入 `WorkspaceBackend` trait（desktop/src/backend.rs）

UI 只认 trait，不关心数据在哪里：

```rust
#[async_trait]
pub trait WorkspaceBackend: Send + Sync {
    async fn load(&self) -> Result<WorkspaceData, AppError>;   // 企业+仓库+商品+盘号
    async fn create_sku(...) -> Result<Sku, AppError>;
    async fn receive_reel(...) / cut_reel(...) / issue_whole_reel(...);
    async fn reserve(...) / release_reservation(...);
    async fn reel_history(...) / reconcile_reel(...);
}
```

- `SoloBackend`：直接调用 `cablepilot-core` 服务（本机 SQLite），幂等键、租户、仓库由后端补齐。
- `BusinessBackend`：reqwest 调用 CablePilot Server（`/api/v1/*`），自动带
  `Authorization: Bearer` 与 `Idempotency-Key`；把服务端 RFC 9457 Problem Details 的
  `detail` 映射为 `AppError::Validation/Conflict/NotFound/Storage`。
- 视图层（workbench/views）从"直接持有 InventoryService"改为"持有 `Arc<dyn WorkspaceBackend>`"，
  所有提交动作变成 `backend.xxx(input)`。领域规则仍然只在 core，UI 不写业务。

### 2. 服务端拆 lib + bin

`cablepilot-server` 增加 lib.rs（routes/state/auth/error 公开），main.rs 只保留 clap 入口。
这让桌面端的集成测试直接复用真实 router，不必伪造 HTTP 层。

### 3. 配对与配置

- 配对页（business_pending.rs）：输入服务器地址 + 访问令牌 → `load()` 验证 →
  写入 `setup.json` 的 `business` 字段 → 进入工作台。
- 启动时已配对：直接连服务器；连不上则回到配对页并提示原因（不丢已配对地址，预填输入框）。
- 访问令牌明文存放在本机配置文件中——这是第一版的已知局限，正式发布前应换 DPAPI/Keychain。
- 手机扫码入库 companion 不是 `WorkspaceBackend` 的第三种实现：它直接调用 CablePilot Server
  的现有 REST API，使用 `user_sessions` 中的移动会话，并复用与桌面 Business 客户端相同的
  租户、组织、角色、仓库/对象范围和幂等规则。桌面端只负责生成一次性配对码/二维码、展示
  已绑定设备和撤销会话；手机端不直连数据库，也不持有服务器凭据。

### 4. 测试策略

`crates/desktop/tests/business_client.rs`：内存 SQLite 起 AppState → 真实 Axum router 监听
随机端口 → `BusinessBackend` 走 HTTP 完成完整业务闭环（配对、商品、入库、预留、零切、
取消预留、整盘出库、追溯、对账），并断言错误令牌被拒、业务错误以 Conflict 传回。
PostgreSQL 的等价行为由 storage 层双数据库契约测试保证（同一套 common::reel_lifecycle）。

## 后果

- Solo 与 Business 共用同一套工作台 UI 和服务层逻辑，新增业务功能只需给两个后端各实现一次
  （或只实现一次：核心规则在 core，两个后端都是薄适配）。
- 已知代价：`BusinessBackend::receive_reel` 每次请求前查询 `/warehouses` 取默认仓库，
  一次多余的往返；等正式的仓库/库位管理进来后改为缓存。
- 向导 → Business 分支现在先落盘 `mode=Business` 再进配对页：配对中途退出，
  下次启动直接进配对页（不会再重走向导），符合"确认后不再询问使用方式"的验收。
