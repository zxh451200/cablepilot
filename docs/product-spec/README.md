# 缆擎 CablePilot 开发包

**版本：2.4.0｜工程规格完成版（首次向导精简 + 手机入库 companion + MySQL 可扩展性定稿）｜规划基准日：2026-11-22｜最近更新：2026-11-29**

缆擎 CablePilot 是面向电线电缆贸易、经销、批发、仓储与裁线业务的原生桌面经营平台。

## 文件说明

- `缆擎_CablePilot_完整产品与技术开发规格.md`：主开发规格，包含品牌、竞品、功能蓝图、技术架构、领域模型、关键 DDL、单据状态机、库存事务、成本、API、权限、切割优化、AI Agent、桌面页面、测试、灾备、部署和 Agent 执行要求；首次向导采用短选项首屏，主要限制直接可见，完整对照按需展开；首发 Solo=SQLite、Business=PostgreSQL，并从第一天保留未来 MySQL Adapter 的扩展边界。
- `AGENT_启动提示词.md`：可以直接复制给 AI 编码 Agent 的首轮启动指令。
- `DATABASE_DEPLOYMENT_DECISION.md`：数据库部署模式与 MySQL 扩展决策摘要。
- `首次启动向导文案.md`：可直接用于 GPUI 首次启动模式选择界面的文案和判断规则。
- `assets/cablepilot-logo.svg`：浅色背景主 Logo。
- `assets/cablepilot-logo-inverse.svg`：深色背景反白 Logo。
- `assets/cablepilot-app-icon.svg`：桌面应用图标源文件。
- `assets/*preview.png`：Logo 与图标预览图。

## 数据库扩展策略

- 首发支持：SQLite（Solo）+ PostgreSQL（Business）。
- MySQL：首发不宣称支持，但从第一天保持可扩展；未来新增 MySQL Repository/Query Adapter、独立 migration 和完整兼容测试，不重写 Domain/Application/业务 API。
- 不使用 SQLx Any 假装 SQL 和事务完全通用；数据库专属差异必须在 Adapter 内显式实现。
- 只有通过库存并发、精度、约束、租户隔离、备份恢复、迁移和性能准入测试后，才能正式发布 MySQL 支持。

## 怎么交给 Agent

1. 将整个 `CablePilot_开发包` 文件夹放进项目仓库的 `docs/product-spec/`（或你现有项目的文档目录）。
2. 确保 Markdown 与 `assets/` 目录保持相对位置，不要单独移动主 Markdown，否则 Logo 相对路径会失效。
3. 将 `AGENT_启动提示词.md` 的内容发给编码 Agent，并让它先完整阅读主规格。
4. 要求 Agent 从 Phase 0 开始，提交 GPUI Windows 技术验证报告；通过后按文档阶段连续开发。
5. 版本锁定、依赖许可证和真实企业经营参数需在实施阶段按文档核验；不能把文档中的规划基线当作已完成的产品事实。

## 产品与技术边界

- 主界面：Rust + GPUI 原生桌面 UI；不使用 WebView、Electron 或网页后台替代。手机仅提供可选的扫码入库 companion，复用服务端 API，不把桌面 UI 缩成手机页面。
- 首次启动在同一屏幕直接展示两种方式的适用对象和实际影响（包括数据位置、电脑共享、服务器、网络、断网、备份、成本和升级），再让用户选择 Solo 或 Business；Solo 自动创建 SQLite，Business 首发配置 Rust Server + PostgreSQL。未来 MySQL 只有通过独立适配器和完整验收后才加入企业服务器的数据库后端选项。
- 企业共享模式：Rust headless 服务 + PostgreSQL；多个客户端不得直接共享打开同一个 SQLite 文件，客户端也不得直连 PostgreSQL。
- Solo 可通过备份、冻结写入、校验和迁移向导升级到 Business；不做未经定义的双向离线同步。
- 库存：追加式库存流水为事实，余额为可重建投影。
- AI：通过类型化业务工具调用应用服务；AI 不拥有任意 SQL、付款或过账权限。

品牌名称为项目采用名称，正式商用前需要自行完成商标、字号和域名核验。

## 工程实现映射（2026-11-25；2026-11-29 补充）

本目录保留产品规划文本，不以规划清单冒充已交付事实。外部 `CablePilot_开发包` 是 2.3.0 输入基线；本目录的 2.4.0 首次向导精简与手机入库 companion 是后续工程变更，当前实现与这些变更一致。当前工程补充实现以下约定：

- 调拨接口采用 `/api/v1/transfers`，状态机比规划中的 `/stock-transfers` 增加显式
  `submitted`、`shipped` 和 `partially_received`；差异关闭使用
  `POST /api/v1/transfers/{id}/close-with-difference`。
- 质量检查采用 `/api/v1/quality/inspections`；提交与审批是两个独立写操作，审批人由服务端
  认证上下文确定，必须与提交人不同。报废写库存调整流水，驳回后允许重新提交；历史查询按
  租户与当前组织过滤。
- 具体落库取舍、权限和 Solo/Business 差异见 `../adr/0003-单据层与AI工具注册表.md`。
- 打印由统一 `PrintService` 冻结授权脱敏 DTO、来源与模板版本、版式参数及规范 SHA-256；首发接入销售订单、采购订单、收货单、销售出库单、调拨单、盘点工作表、往来对账单和缆盘/余料标签。PDF 内嵌 Noto Sans SC，Windows 设备适配使用 GDI；`spooled` 只表示已提交系统后台。
- 打印操作权限与资源数据范围分别校验；仓库内置角色默认拒绝成本字段，但调拨等来源仍提交成本快照，响应按字段权限脱敏。跨组织引用采用不泄露存在性的 404。
- Windows 内测交付为未签名的 portable ZIP，包含可执行文件、README、版本清单、SHA-256 校验和及第三方许可；不是安装包，也不宣称自动升级。

## v2.4.0 本次更新

- 首次启动向导改为短选项首屏，只显示数据位置、服务器需求和主要限制。
- 8 项详细对照默认收起，用户点击“查看详细区别”后展开。
- 确认页精简为一段摘要和主要限制；保留“帮我判断”和明确确认流程。
- 新增手机扫码入库 companion：桌面配对/撤销、手机扫描内部 SKU 或厂家条码、复用现有入库 API 与权限/幂等/审计；互联网访问要求 HTTPS。

## v2.3.0 历史更新

- 将首次启动使用方式选择改为同屏影响对比，普通用户不需要猜两个选项的区别。
- 明确人数不是判断标准：同一台电脑多人轮班选 Solo；两台电脑共享实时数据选 Business。
- 显示服务器、网络、备份、成本、断网和后续升级影响。
- 增加确认前动态摘要和目标用户可用性测试验收要求。
