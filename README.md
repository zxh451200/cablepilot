# 缆擎 CablePilot

电线电缆行业桌面经营软件。产品规格见 [docs/product-spec](docs/product-spec/README.md)。

当前内测版本：**2.4.0**（Windows x64 portable ZIP，未签名）。

## 技术栈

全部使用各自领域的主流成熟开源组件，没有自研框架。许可证都是可商用的宽松协议。

| 用途 | 组件 | 许可证 |
|---|---|---|
| HTTP 服务 | [Axum](https://github.com/tokio-rs/axum)（Rust 里地位类似 Go 的 Gin） | MIT |
| AI Provider 与 PDF 文本提取 | reqwest（rustls）+ lopdf | MIT / Apache-2.0 |
| 访问令牌校验、日志中间件 | [tower-http](https://github.com/tower-rs/tower-http) | MIT |
| 命令行参数 | [clap](https://github.com/clap-rs/clap) | MIT / Apache-2.0 |
| 数据库 | [SQLx](https://github.com/launchbadge/sqlx) + SQLite（单机）/ PostgreSQL（企业） | MIT / Apache-2.0 |
| 桌面界面 | [GPUI](https://www.gpui.rs/) + [GPUI Kit](https://github.com/longbridge/gpui-kit) 组件库 | Apache-2.0 |
| PDF 与中文打印 | [printpdf](https://github.com/facundoolano/printpdf) + 内置 Noto Sans SC | MIT / Apache-2.0；字体 SIL OFL 1.1 |
| 打印校验二维码 | [qrcode](https://github.com/kennytm/qrcode-rust) | MIT / Apache-2.0 |
| 原生文件对话框 | [rfd](https://github.com/PolyMeilex/rfd) | MIT |
| 内容哈希 | sha2 | MIT / Apache-2.0 |
| 本机数据目录 | [directories](https://github.com/dirs-dev/directories-rs) | MIT / Apache-2.0 |
| 精确数值 | [rust_decimal](https://github.com/paupino/rust-decimal) | MIT |
| 序列化 / 时间 / ID | serde、time、uuid | MIT / Apache-2.0 |
| Excel/CSV 导入与压缩包边界检查 | calamine、csv、zip | MIT / Apache-2.0 |

不使用 GPL / AGPL / SSPL / 需要商业授权的组件（规格 0.1 第 10 条）。
引入新依赖前先核对许可证，并在本表补一行。

### 依赖发布检查

```powershell
cargo deny --locked check advisories bans licenses sources
pwsh -NoProfile -File scripts/generate-sbom.ps1 -OutputPath D:\tmp\cablepilot-sbom.json
pwsh -NoProfile -File scripts/audit-dependencies.ps1 -ReportPath D:\tmp\cablepilot-audit.json
```

SBOM 使用 CycloneDX 1.6，包哈希取自 `Cargo.lock`。审计脚本发现漏洞时默认以非零退出码阻止发布；`-ReportOnly` 仅用于采集报告，不能视为通过。未维护警告单独报告，发布时仍需人工评估。

## 目录结构

```
cablepilot/
├── Cargo.toml                    # workspace，统一管理依赖版本
├── crates/
│   ├── core/                     # 业务核心（不依赖数据库、界面、HTTP）
│   │   └── src/
│   │       ├── domain/           #   业务规则：盘号、库存、数量精度、切割配盘、使用方式判断
│   │       ├── services/         #   业务用例：入库、零切、整盘出库、对账、创建账套
│   │       ├── repository.rs     #   数据库接口（trait）
│   │       └── error.rs
│   ├── storage/                  # 数据库实现
│   │   ├── migrations/sqlite/    #   SQLite 建表脚本
│   │   ├── migrations/postgres/  #   PostgreSQL 建表脚本
│   │   ├── src/sqlite.rs
│   │   ├── src/postgres.rs
│   │   └── tests/                #   两种数据库跑同一套业务测试
│   ├── server/                   # 企业服务器（Business 模式）
│   │   └── src/
│   │       ├── main.rs           #   命令行入口（clap）
│   │       ├── routes/           #   路由，一个资源一个文件
│   │       ├── auth.rs           #   请求头工具
│   │       ├── state.rs
│   │       └── error.rs          #   统一错误响应
│   └── desktop/                  # 桌面客户端
│       └── src/
│           ├── main.rs
│           ├── lib.rs            #   模块组装（集成测试复用 backend）
│           ├── app.rs            #   主窗口，负责切换页面
│           ├── backend.rs        #   WorkspaceBackend：Solo=本机服务，Business=服务器 HTTP
│           ├── business_pending.rs  # Business 服务器配对页
│           ├── workbench.rs      #   工作台外壳（顶栏、导航、公用小部件）
│           ├── views/            #   页面，一个页面一个文件
│           │   ├── setup_wizard/     # 首次启动使用方式向导
│           │   ├── reel_table.rs     # 盘号库存（行内操作入口）
│           │   ├── receive.rs        # 采购入库
│           │   ├── cut.rs            # 零切出库
│           │   ├── issue_whole.rs    # 整盘出库
│           │   ├── cut_plan.rs       # 切割配盘（方案生成 + 执行）
│           │   ├── reel_trace.rs     # 盘号追溯与对账
│           │   ├── transfers.rs      # 调拨单、在途、收货与差异关闭
│           │   ├── quality.rs        # 质量检查、放行、驳回与报废审批
│           │   ├── returns.rs        # 采购/销售退货、审批、过账与待检子盘
│           │   ├── printing.rs       # 冻结快照、中文 PDF 与 Windows 后台打印
│           │   ├── skus.rs           # 商品资料
│           │   └── business_pending.rs
│           ├── views/            # 页面，一个页面一个文件
│           │   └── printing.rs       # 打印中心：来源、版式、预览、导出与设备提交
│           ├── theme.rs          #   颜色
│           └── config.rs         #   本机配置
└── docs/product-spec/            # 产品规格原文和 Logo
```

调用方向固定为：`desktop` / `server` → `core::services` → `core::repository`（trait）← `storage` 实现。

新增一个业务功能，按这个顺序改：
1. `core/src/domain/` 加业务规则（含单元测试）
2. `core/src/services/` 加用例
3. `storage/src/sqlite.rs` 和 `storage/src/postgres.rs` 各写一份 SQL
4. `server/src/routes/` 加接口，或 `desktop/src/views/` 加页面

### 第二轮交付（单据与经营层）

- **业务伙伴**（客户/供应商/两者）：编码、账期、信用额度、冻结；联系人 core+server 已支持
- **采购**：采购订单状态机（草稿→确认→部分到货→收齐）+ 收货单过账（复用统一入库入口）→ 应付自动形成（按供应商账期）
- **销售**：销售订单状态机（草稿→确认含信用额度检查→部分交付→交付）+ 三种交付（零切/整盘/按数量）→ 应收自动形成（按客户账期）
- **财务往来**：应收应付核销（部分结清→结清），超额/重复/作废拒绝
- **盘点调整**：盘盈/盘亏差异过账（长度、成本按比例同步、流水与事件）
- **报表**：销售/采购/库存/财务四块实时汇总
- **AI Typed Tool Registry**（规格 28）：5 个工具（库存汇总/盘号查询/订单汇总/财务汇总/配盘建议草稿），schema 化参数 + 权限 + 审计；AI 不接触 SQL，草稿需人工确认
- **AI Provider 与持久化 RAG**：OpenAI 兼容/Ollama 适配器，默认确定性离线模式；API Key 只从部署环境变量读取。PDF/TXT/CSV 经附件 ACL 授权后切片、 Embedding 并持久化到 SQLite/PostgreSQL；检索返回标题、版本、哈希与字符定位，问答校验引用或证据不足声明，14 项领域评测覆盖金额、配盘、权限、工具拦截与引用完整性
- **受控期初库存**：CSV/XLSX 模板导入、逐行错误与修复建议、文件哈希防重、录入/审批/过账职责分离、库存余额与流水/盘号事件/审计/Outbox 原子提交，并提供 SKU/仓库/盘号核对报告
- **CSV 导出**：商品/盘号/应收应付（UTF-8 BOM），服务端 `/export/*` 与桌面端均可
- **权限体系**：用户（Argon2id）、默认角色目录（6 角色）、14 权限点、登录会话（哈希存储）、每路由权限检查；Business 登录页（用户名密码 / 引导令牌）
- **迁移**：`cablepilot-server import-solo <sqlite> "企业名"`（目标库必须为空、主数据+盘号账面迁移、原库只读归档）
- 服务端路由达 30+：采购/销售/财务/AI/导出全套

测试以 `cargo test --workspace` 的实际结果为准；包含 core 领域规则、SQLite/PostgreSQL 共享契约、
真实 Axum router 接口测试，以及桌面 `BusinessBackend` 端到端测试。

### 第三轮验证（2026-11-26）

- `cargo test --workspace`：197 项通过、0 失败；其中 PostgreSQL 套件有 2 项运行时契约因未配置
  `CABLEPILOT_TEST_DATABASE_URL` 提前返回，不能算作真实 PostgreSQL 运行验证。
- `cargo check --workspace --all-targets`、严格 Clippy、`cargo fmt --all -- --check` 均通过。
- Windows 原生桌面重新构建并通过隔离 SQLite 数据完成 GUI 回归：商品与盘号入库、质量提交/独立审批放行、
  80 米整盘调拨从草稿到已收货；核对库存余额、追加式库存流水、盘号事件与审计记录一致。
- 调拨结果：`TO-202611-000001` 版本 6、状态 `received`，WH01 出库与 WH02 入库均为 80 米/800 元，在途为 0。
- 开发包规格原文与向导文案副本校验和未变化；GUI 回归期间桌面进程保持响应，无 panic。

### 第四轮退货闭环验证（2026-11-26）

- `cargo test --workspace`：207 项通过、0 失败；其中 PostgreSQL 套件有 2 项运行时契约因未配置
  `CABLEPILOT_TEST_DATABASE_URL` 提前返回，不能算作真实 PostgreSQL 运行验证。
- 采购/销售退货均通过真实 Axum router + HTTP `BusinessBackend` 回归：累计超退、乐观版本冲突、
  组合权限、稳定幂等键、采购库存/应付冲减、销售待检子盘/应收冲减均已覆盖；Solo 采购退货另验证多行草稿编辑保留。
- Windows 原生桌面完成采购退货 GUI 闭环：供应商 → 采购订单 → 确认 → 收货过账 → 退货草稿 →
  提交审批 → 批准 → 过账；`PR-202611-000001` 最终为 posted/v3。
- GUI 数据库一致性断言通过：`GUI-RETURN-REEL` 由 20 米/200 元变为 15 米/150 元；
  退货追加流水为 -5 米/-50 元，应付贷项为 -50 元且仅一张，创建/提交/批准/过账审计与盘号事件齐全。
- `cargo check --workspace --all-targets`、严格 Clippy、`cargo fmt --all -- --check` 和桌面构建均通过；
  销售退货已由自动化端到端测试覆盖，单独销售退货 GUI 回归见第六轮。

### 第五轮首次启动向导验证（2026-11-26）

> 本节记录 2.3 版历史验证。2026-11-28 的 2.4 版已改为短选项首屏，8 项对照默认收起，确认页只显示摘要和主要限制。

- `cargo test --workspace`：210 项通过、0 失败；严格 Clippy、格式检查和桌面构建均通过。
  PostgreSQL 套件有 3 项运行时契约因未配置 `CABLEPILOT_TEST_DATABASE_URL` 提前返回，不能算作真实 PostgreSQL 运行验证。
- 首次向导按权威文案完整展示多机实时共享问题、Solo/Business 适用对象与实际影响、8 项常开对照表和 4 条典型情况；
  宽窗口左右等宽分栏，窄窗口纵向堆叠，风险说明使用正文级字号和高对比度。
- Windows 原生桌面通过 UIA + 真实鼠标/键盘回归：初始两项均未选择，直接按回车不会默认选择；
  “帮我判断”三问只给推荐、不自动选择或确认；Business 使用键盘选择并确认成功。
- 两种动态摘要均显示数据位置、其他电脑、服务器、网络、备份、维护和升级影响，并验证“返回修改”和
  “暂不选择，退出向导”；退出后隔离目录中没有 `setup.json` 或业务数据库。
- Business 确认后写入 `mode=business`、保留 `business=null` 并进入服务器配对页，没有创建 Solo 数据库或静默降级；
  Solo 确认后写入 `mode=solo`、启用每日自动备份、创建 SQLite 并进入真实工作台。
- 选项和帮助按钮使用 GPUI 原生 Button，暴露稳定 AutomationId、键盘焦点、选中状态和包含主要限制的无障碍名称；
  对照表与典型情况已通过真实滚轮截图核对，没有折叠。中文 IME、150%/200% 缩放和多显示器仍待专项验证。

### 第六轮退货实机与视觉回归（2026-11-27）

- Windows 原生桌面完成销售退货 GUI 闭环：选择客户与原交付行 → 创建 5 米草稿 → 批准 → 过账入待检；
  `SR-202611-000001` 最终为 posted/v3。
- GUI 数据库一致性断言全部通过：原成本 50 元恢复到独立待检隔离子盘，子盘为 5 米/50 元；
  应收贷项为 60 元且仅一张，库存流水为 +5 米/+50 元并计入冻结，盘号事件与创建/批准/过账审计齐全。
- 修复工作区标签只显示图标不显示文字的问题；退货页补齐采购/销售来源空状态、跳转提示、状态中文文案和表格层级，
  主操作改为标题行内的紧凑蓝色按钮，移除重复外边距和通栏大按钮。
- 使用 DPI 感知截图在 125% 缩放下核对完整原生窗口：宽窗口与窄窗口的页头、来源区、表单和列表均未被裁切，
  采购/销售切换和空状态操作可见；150%/200%、多显示器与中文 IME 仍待专项实机验证。

### 第七轮打印与 PDF 实机验证（2026-11-28）

- 桌面打印渲染器 17 项测试全部通过；覆盖首发 8 类来源、A4/A5、分页、脱敏、模板/快照校验与二维码布局。
- Windows 原生 GUI 完成八类来源检查、销售订单预览和真实 PDF 导出；导出的 A4 单据内嵌 Noto Sans SC，
  中文标题、客户、明细、合计、签收栏和页码均可见，PDF SHA-256 与 `document.print.exported` 审计一致。
- 修复多个文本共用同一 PDF 文本对象导致相对坐标累加、正文落到纸张外的问题；每段文本改为独立文本对象。
  位图渲染与可见文本边界检查已确认全部正文位于页面内。
- Windows GDI 已通过 `Microsoft Print to PDF` 真实提交后台任务并生成 A4 PDF：1 页、25 个可见文本 run、
  内嵌中文字体、正文/合计/签收栏/页码均可见；输出 SHA-256 为
  `4ac625e560192026aa3c71095cc28da4f5df188c59c1d47e985f619606ead707`。
- 修复 GDI 右对齐文本使用 PDF 字库度量导致标题超出页边的问题，改为 `GetTextExtentPoint32W` 按设备字体实测宽度。
- 最终 `cargo test --workspace`：411 项通过、0 失败、1 项真实打印测试按设计忽略；全目标检查、严格 Clippy 和格式检查均通过。

### 第八轮 Windows 内测便携包验证（2026-11-28）

- `scripts/package-windows.ps1` 已完成 Release 构建并生成 `CablePilot-beta-windows-x64-portable.zip`；
  包内 `version.json` 为 2.4.0 beta、明确标记未签名，便携 ZIP 不等同于正式签名安装包。
- ZIP 使用标准正斜杠相对路径；`scripts/verify-package.ps1` 已验证必需条目、路径安全、版本/产物名、
  可执行文件 SHA-256、README、版本清单及 6 份第三方许可，共 9 个文件全部通过 SHA-256 校验。
- 解压后的 `CablePilot.exe` 实机通过 22 项导航展开/折叠/恢复、打印中心多标签打开/关闭和进程响应检查；
  四张 1600×1016 截图已人工核对，菜单、侧栏、表格、标签与状态栏均正常。
- 当前便携包不提供自动升级；正式签名安装包与升级流程仍未实现。

## 从零跑起来

1. 安装 Rust：<https://rustup.rs>（项目根目录的 `rust-toolchain.toml` 会自动选 stable）。
2. 跑测试（不需要任何数据库，SQLite 用内存库）：

   ```bash
   cargo test
   ```

3. 跑 PostgreSQL 测试（可选）：

   ```bash
   export CABLEPILOT_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1/cablepilot_test
   cargo test -p cablepilot-storage --test postgres
   ```

4. 跑桌面端（需要图形界面）：

   ```bash
   cargo run -p cablepilot-desktop
   ```

   开发时可以用 `CABLEPILOT_DATA_DIR=./.local-data` 把数据放在项目目录，删掉这个目录就能重新看到首次启动向导。

5. 跑企业服务器：

   ```bash
   export DATABASE_URL=postgres://cablepilot:密码@127.0.0.1/cablepilot
   cargo run -p cablepilot-server -- init "某某电缆有限公司"
   export CABLEPILOT_API_TOKEN=$(openssl rand -hex 32)
   cargo run -p cablepilot-server -- serve
   curl http://127.0.0.1:8080/api/v1/health
   ```

   对外提供服务时放在 Nginx/Caddy 等 HTTPS 反向代理后面，数据库端口不要对外开放。

6. 构建 Windows 内测便携包（未签名 ZIP，不是安装包）：

   ```powershell
   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-windows.ps1
   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/verify-package.ps1 -PackagePath dist/CablePilot-beta-windows-x64-portable.zip
   ```

   包内包含 `CablePilot.exe`、README、`version.json`、`SHA256SUMS.txt` 和第三方许可；不提供自动升级。

### AI Provider 配置（Business）

未设置 `CABLEPILOT_AI_BASE_URL` 时使用确定性离线 Provider，不向云端发送资料。配置后支持 OpenAI 兼容端点或 Ollama：

```bash
export CABLEPILOT_AI_BASE_URL=https://your-provider.example/v1
export CABLEPILOT_AI_PROVIDER=openai_compatible
export CABLEPILOT_AI_MODEL=your-chat-model
export CABLEPILOT_AI_EMBEDDING_MODEL=your-embedding-model
export CABLEPILOT_AI_API_KEY_ENV=CABLEPILOT_AI_API_KEY
export CABLEPILOT_AI_API_KEY=your-secret
export CABLEPILOT_AI_TIMEOUT_MS=30000
export CABLEPILOT_AI_MAX_RETRIES=1
cargo run -p cablepilot-server -- serve
```

Ollama 将 `CABLEPILOT_AI_PROVIDER` 设为 `ollama`，`BASE_URL` 设为服务根地址（例如本机 `http://127.0.0.1:11434`，不要带 `/v1`）。密钥不写入业务配置、响应或审计；修改 Provider/嵌入模型后应重新建立知识索引。授权接口位于 `/api/v1/ai/chat`、`/ai/knowledge`、`/ai/knowledge/search`、`/ai/grounded-chat`、`/ai/provider` 与 `/ai/evaluations`。

### 健康检查、诊断与本地许可

- `GET /api/v1/health` 无需登录，只返回固定状态分类，不暴露数据库错误、业务数据或任务输入/输出。配置数据库时同时检查公司数据、未发布 Outbox 和失败后台任务；单次检查有 3 秒上限，积压或失败任务返回 `degraded`，数据库不可用返回 503。
- 桌面“系统设置 → 诊断”在用户选择保存路径后，于后台生成本地 ZIP。归档仅含 `diagnostic.json` 与 `README.txt`，收集应用版本、数据库/schema、备份、附件数量和许可元数据，不包含令牌、密码、服务器地址、业务行、附件内容、环境变量或原始数据库错误。
- 本地 `license.json` 是离线结构校验，不是加密许可；许可到期或版本不足只作提示，不阻止业务数据访问、备份和导出。Advanced 功能仍需服务端授权，当前没有可绕过校验的高级业务入口。

### PostgreSQL 备份与隔离恢复

以下命令使用 PostgreSQL 官方客户端。Business 逻辑备份是数据库、附件元数据和附件对象组成的同一 schema-2 恢复点；备份脚本通过导出快照与附件表共享锁保证一致性，恢复脚本在发布对象目录前逐项核对租户、组织、元数据、对象集合、大小和 SHA-256。旧版仅含数据库的备份不再被恢复脚本接受。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/backup-postgres.ps1 -DatabaseUrl $env:DATABASE_URL -OutputDirectory backups -AttachmentDirectory $env:ATTACHMENT_DIRECTORY
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/restore-postgres.ps1 -DatabaseUrl $env:RESTORE_DATABASE_URL -BackupPath backups/cablepilot-YYYYMMDDTHHMMSSZ.dump -AttachmentTargetDirectory $env:RESTORE_ATTACHMENT_DIRECTORY
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/test-postgres-recovery.ps1 -SourceDatabaseUrl $env:DATABASE_URL -BackupPath backups/cablepilot-YYYYMMDDTHHMMSSZ.dump
```

恢复目标库默认必须为空，附件目标目录必须尚不存在，拒绝覆盖和跨租户恢复。演练脚本创建唯一临时库和临时附件目录，逐表比对行数，并比对附件元数据、对象集合及哈希，结束后只删除该脚本创建的临时资源。

### PostgreSQL WAL 归档与 PITR（数据库）

WAL/PITR 脚本已实现，但**只覆盖 PostgreSQL 集群，不包含附件对象**。附件必须另做冻结写入/导出快照或存储级一致性快照，并与对应恢复点关联；不能把 PITR 称为附件的一致备份。WAL 归档目录还应由企业备份流程加密、异地复制和独立保管。

```powershell
# 默认 DryRun：执行 SHOW 检查并打印配置/ALTER SYSTEM 计划，不修改服务器。
# ArchiveDirectory 必须由调用者显式加一层双引号；不接受未加引号的路径。
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/configure-postgres-pitr.ps1 -DatabaseUrl $env:DATABASE_URL -ArchiveDirectory '"D:\postgres\wal-archive"' -WalLevel replica -MaxWalSenders 10 -WalKeepSizeMB 1024 -ArchiveTimeoutSeconds 300
# 仅超级用户可显式 -Apply；脚本执行 ALTER SYSTEM + pg_reload_conf()，不会自动重启。
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/configure-postgres-pitr.ps1 -DatabaseUrl $env:DATABASE_URL -ArchiveDirectory '"D:\postgres\wal-archive"' -Apply

# 一致物理基础备份；输出目录的下一级是新的 base 目录，旁挂 manifest/SHA256。
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/backup-postgres-base.ps1 -DatabaseUrl $env:DATABASE_URL -OutputDirectory backups -WalArchiveDirectory 'D:\postgres\wal-archive'

# 默认只校验基础备份文件哈希、manifest 和 WAL 段，生成本地/控制台恢复计划。
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/restore-postgres-pitr.ps1 -BaseBackupPath backups/cablepilot-base-YYYYMMDDTHHMMSSZ-xxxxxxxx -WalArchiveDirectory 'D:\postgres\wal-archive' -TargetDataDirectory 'D:\pitr-drill\data' -RecoveryTargetTime '2026-11-29T10:30:00Z' -Port 55432 -PlanPath backups/pitr-plan.json
# -Apply 才创建并启动恢复集群；目标目录必须仍不存在，恢复完成后保持隔离且可写。
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/restore-postgres-pitr.ps1 -BaseBackupPath backups/cablepilot-base-YYYYMMDDTHHMMSSZ-xxxxxxxx -WalArchiveDirectory 'D:\postgres\wal-archive' -TargetDataDirectory 'D:\pitr-drill\data' -RecoveryTargetTime '2026-11-29T10:30:00Z' -Port 55432 -Apply

# 离线安全/AST 自测；真实演练会创建唯一临时集群，绝不连接现有实例。
pwsh -NoProfile -File scripts/test-postgres-pitr-safety.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/test-postgres-pitr.ps1
```

PITR 配置默认 `wal_level=replica`，确有逻辑解码/复制槽需求时才用 `logical`；`archive_mode`、`max_wal_senders` 等部分设置需要重启，脚本只提示并通过批准的服务管理器重启。`restore-postgres-pitr.ps1` 的 `RecoveryTargetTime`/`RecoveryTargetXid`/`RecoveryTargetLsn` 三选一，时间必须带 `Z` 或 `+/-HH:MM`；恢复后检查 `pg_is_in_recovery()=false`、`recovery.signal` 消失、控制数据状态和基本目录/端口隔离。恢复集群继承基础备份的 `pg_hba.conf`，如需密码认证，由调用环境提供 `PGPASSWORD` 或相应认证配置。

**已验证边界：** PowerShell AST 解析和离线安全断言已通过（路径引用、默认 DryRun、目标存在拒绝、WAL 缺段、基础备份哈希篡改、危险清理边界及合成恢复计划）；未连接任何 PostgreSQL。**未验证边界：** 当前环境缺少 `initdb`/`pg_ctl`/`pg_basebackup` 等工具，真实临时集群 PITR 演练在工具前置检查时明确失败，未冒充通过；真实 `SHOW`/`ALTER SYSTEM`、基础备份和恢复到中间时间点的 PostgreSQL 演练仍未完成。脚本已实现不等于当前环境已完成真实 PostgreSQL 验证。

### 手机扫码入库（Business）

1. 桌面端连接企业服务器，进入「系统设置 → 手机入库」，点击「生成配对二维码」。
2. 手机相机扫码，或在手机浏览器打开服务器地址的 `/mobile`，输入 10 位配对码。配对码 5 分钟有效、一次使用成功即失效。
3. 在「商品资料」中编辑商品，登记一个或多个厂家条码；商品内部编码始终可以直接扫码识别。
4. 手机端扫描商品条码，再扫描或输入盘号，选择仓库并填写长度、成本、批次和质量状态，确认入库。提交复用电脑端采购入库接口和原有权限、仓库范围及幂等校验；商品必须启用且账号具有该商品的数据范围。仅有入库权限的账号也可读取允许的仓库列表。
5. 绑定手机会话有效期 30 天。桌面端「刷新已绑手机」可查看设备，「移除」会立即撤销该手机会话；手机端也可移除自己的设备。

网络要求：

- 局域网：服务器监听 `0.0.0.0`，手机与服务器处于可互通的网络。桌面端保存的服务器地址必须是手机能访问的主机名或局域网 IP，不能是 `127.0.0.1` / `localhost`；防火墙只向可信局域网开放服务端口。
- 互联网：使用域名、可信 HTTPS 证书和反向代理。手机相机通常要求安全上下文，互联网地址不要直接用明文 HTTP。
- 手机浏览器不支持自动条码识别时，仍可手动输入商品条码和盘号。页面只缓存静态外壳，不缓存登录令牌、配对响应或业务接口数据。

## 当前进度

已实现：
- 盘号入库、零切（损耗、公差校验、成本按长度分摊）、整盘出库、幂等提交
- 库存流水只追加（数据库触发器强制）、余额投影、盘号对账
- SQLite 一致性备份（`VACUUM INTO`）
- 切割配盘算法（最佳适配 / 先进先出两种策略，输出废料、可售余料、盘数、库位数和缺口说明）
- 首次启动使用方式向导（Solo / Business 影响对比、帮我判断、确认摘要）
- **Solo 桌面工作台（GPUI 原生界面，全部对接真实业务服务和 SQLite）**：
  - 盘号库存页：高密度表格（商品、批次、原始/剩余/可用/预留、成本、状态）+ 行内操作（零切 / 整盘出库 / 追溯跳转）
  - 采购入库页：选择商品 → 盘号、批次、长度、成本、质检状态，提交即过账（幂等键自动生成）
  - 零切出库页：选盘 → 计划/实际/损耗/公差，超出公差拒绝过账
  - 整盘出库页：风险提示 + 二次确认，有预留的盘给出明确原因
  - 切割配盘页：需求行编辑、损耗/最小可售余料/策略参数、确定性方案生成 + 按方案的每一刀逐笔过账；宽窗口左右分栏（输入 | 方案）
  - 预留管理页：按订单预留/取消预留一段长度（预留不产生库存流水，预留的长度不能切、不能整盘出库）
  - 盘号追溯页：事件流水 + 只读对账（记录 / 事件重算 / 流水重算 / 余额投影 四处核对）
  - 商品资料页：商品列表 + 新增（盘号管理默认开启，按米计量）
- **Business 模式端到端可用**：配对页（服务器地址 + 访问令牌，验证后保存）→ 同一套工作台
  走服务器 API（`WorkspaceBackend` 抽象，`BusinessBackend` 用 reqwest 调用 Axum 服务，
  自动带 Bearer 与幂等键；见 ADR 0002）
- 服务端新增 `GET /warehouses`；`/reels/{id}/reserve`、`/reels/{id}/release-reservation`；
  Bearer 校验为自定义常数时间比较；crate 拆分 lib + bin 供集成测试复用 router
- **库存调拨闭环**：桌面调拨页支持草稿 → 提交 → 审批 → 发出 → 在途 → 按行实收 → 关闭；
  盘号冻结桶随货迁移，差异关闭必须填写原因并将未收数量作为报损冲销，不自动恢复来源仓库存
- **质量检查闭环**：桌面质量检查页支持提交、历史查询、放行、驳回和二次确认报废；
  提交检查立即冻结盘号，审批人不得与提交人相同，驳回后可重新提交；报废清空长度与成本并写库存调整流水
- **采购/销售退货闭环**：从真实收货/交付行建单，采购退货冲减库存成本、累计可退数量并形成应付贷项；
  销售退货按原成本生成待检子盘并形成应收贷项；部分多次退货按累计比例结转，尾差归最后一笔。
  桌面支持采购草稿多行保留编辑、提交/批准/取消/过账，以及销售退货批准/拒收/取消/过账；
  Business API 强制组合权限与幂等键，Solo 记录稳定本机审计操作人
- **Business 多用户**：用户名密码登录、会话撤销、角色权限和每请求授权版本校验；
  写请求携带 `Idempotency-Key`，返回冲突时不会产生第二笔业务流水
- **手机扫码入库**：桌面一次性配对二维码、30 天手机会话与即时撤销；手机浏览器支持商品内部编码 / 厂家条码识别、
  盘号扫描、手动录入和网络重试幂等；局域网与 HTTPS 互联网访问复用原有入库、租户、角色和仓库范围校验
- Business 端到端集成测试：内存 SQLite + 真实 router + HTTP 客户端完成调拨、质量审批等业务闭环
- **原生 Windows 工作台**：菜单、紧凑侧栏、多标签、数据表与状态栏层级；22 项导航支持展开/折叠并恢复，窗口位置与大小持久化，打印中心可独立于销售模块打开
- **原生打印中心**：首发覆盖 A4/A5 销售订单、销售报价单、采购订单、收货单、销售出库单、调拨单、盘点工作表、往来对账单、质量检验单与缆盘/余料标签；统一 PrintService 冻结授权脱敏快照、来源/模板版本、参数与规范哈希，支持预览、边距、方向、打印机、份数、PDF 导出和失败重试。PDF 内嵌 Noto Sans SC，Windows 通过 GDI 提交到系统打印后台；`spooled` 仅表示已提交，不代表纸张已打印成功
- **只读 AI 桌面面板**：通过类型化工具查询库存、盘号、订单、财务与配盘建议草稿，不直接访问 SQL，不执行过账或付款
- **盘具借还与押金**：企业级开关、独立盘具资产、借出/归还/遗失/报废、押金负债台账与只追加流水；Solo/Business 共用领域服务，Business 额外执行对象范围与 `finance.amount` 字段权限，隐藏金额时桌面显示“已隐藏”而不是零

已知边界：
- Windows Business 客户端令牌通过 DPAPI 加密保存在本机 `setup.json`；当前仅支持 Windows 安全保存，
  其他平台的双向密钥链适配待实现
- Solo 没有登录账号体系，质量提交/审批使用两个稳定的本机审计角色；它满足职责分离审计，
  但不能替代 Business 模式的真实用户认证
- USB HID 扫码枪的连续扫码、GS1 规则配置与实体扫码设备验证
- PostgreSQL 真实运行时契约尚未验证（需要测试数据库）；当前通过的是 SQLite 与 HTTP/领域自动化测试
- Excel/CSV 导入任务、任务中心与 Outbox 恢复 Worker、受控期初库存、AI Provider/持久化 RAG/领域评测已实现；PostgreSQL 备份/隔离恢复脚本已提供但未实测
- 盘具借还/押金已实现企业开关、独立资产台账、借还/遗失/报废、押金收取/退还/没收、字段权限与桌面入口；SQLite/HTTP/桌面自动化验证完成后仍需补充 PostgreSQL 与原生界面实机回归。签名安装包与自动升级代码已实现，真实签名、更新与回滚演练尚未完成
- PostgreSQL WAL/PITR 配置、基础备份、隔离恢复与临时集群演练脚本已实现；当前仅通过 AST/离线安全测试，真实 PostgreSQL PITR 演练因工具/实例前置条件不足未完成，附件一致性快照仍需独立实施
- 期初库存已完成 Core 与 HTTP 自动化闭环及桌面接线；PostgreSQL 真实库迁移/契约与桌面原生界面实机回归仍待补做
- 报价单与质检单打印已实现授权、脱敏、版本校验和 PDF 渲染；桌面打印中心实机预览与系统后台打印回归仍待补做
- 首次启动向导完整鼠标/键盘流程已通过；中文 IME、高 DPI、多显示器、签名安装包与自动升级仍需补充实机 GUI 验证；接口与领域行为以自动化测试为准
- 因此当前版本是可内测的 2.4.0，不代表产品规格中的所有任务已完成或可正式商用交付
