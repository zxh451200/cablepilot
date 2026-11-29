# ADR 0001 — 桌面端 GPUI 技术基线与首轮实机验证结论

日期：2026-11-23
状态：已接受

## 背景

主规格与 `AGENT_启动提示词.md` 要求：主 UI 必须是 GPUI 原生桌面界面；首轮启动先完成真实
Windows 10/11 x64 平台验证（Phase 0），输出 `GPUI_PLATFORM_VALIDATION.md`，并对每个技术偏离写 ADR。
本 ADR 固定桌面端技术选型和首轮验证中发现并修复的偏离。

## 决策

### 1. UI 框架：gpui-kit 0.7.3（唯一 UI 依赖）

- gpui-kit 重新导出匹配版本的 GPUI（`gpui_kit::*` 即 `gpui::*`），组件库为 `gpui_component`
  （`gpui_kit::component`），含 Input/Select/Radio/Table/Dialog 等全套控件，许可证 Apache-2.0。
- 桌面端 Tokio 运行时与 GPUI UI 线程分离：`main.rs` 建 `tokio::runtime::Runtime`，把 `Handle`
  传入根组件；本机 SQLite 查询快，UI 回调里用 `Handle::block_on` 同步等待（已有注释声明耗时操作
  再改后台任务）。这个模式在实机冒烟中验证可用，无死锁。

### 2. 组件 API 约定（踩坑记录，写代码前先看这里）

- `gpui::prelude::FluentBuilder`（`use gpui_kit::prelude::FluentBuilder as _;`）提供 `.when` /
  `.when_some`；不导入就用不了。
- Button 的 `.primary()/.ghost()/.danger()` 来自 `gpui_kit::component::button::ButtonVariants`
  trait，用 `use gpui_kit::component::button::*;` 引入。
- 输入框：`Entity<InputState>` 必须 `cx.new(|cx| InputState::new(window, cx)...)` 创建（需要
  `&mut Window`），读值 `state.read(cx).value()`，写值 `set_value(v, window, cx)`。因此表单
  Entity 延迟到第一次渲染时创建（见 `Workbench::ensure_forms`）。
- 闭合样式选择行（picker_row）用 `div().id(...).on_click(cx.listener(...))` 实现，语义组件
  Select 需要自写 delegate，第一版不引入。
- `Entity::update` / `cx.new` 在 `Context<T>` 上直接可用（Deref 到 App）。

### 3. 首轮实机验证中修复的偏离（全部有对应代码提交）

1. `SourceDocumentType` 缺 `#[derive(Hash)]`（`SourceRef` 用了 Hash）— 补齐。
2. tower-http `ValidateRequestHeaderLayer::bearer` 需要 `auth` feature 且已被标记 deprecated
   （"too basic to be useful"）— 改为自定义 `BearerValidator`（常数时间比较 + 统一 401
   Problem Details），不再依赖弃用 API。
3. `domain/cutting.rs` 测试模块缺 `Decimal` import；`shortage_counts_each_missing_piece` 的
   断言数学错误（10 米 + 损耗 0.5 实际能切 1 根 9 米，不是 0 根）— 修正断言并补第二个用例。
4. 配盘页原为单栏长页，“执行”按钮落在滚动区外不可点 — 改为宽窗口左右分栏（输入 | 方案），
   窄窗口纵向堆叠。

## 后果

- 桌面端进入可运行闭环，Phase 1 的业务页面全部落在真实服务层上（详见
  `GPUI_PLATFORM_VALIDATION.md`）。
- 引入任何新 GPUI 组件前，先在 `crates/desktop` 里用最小用法试编译，避免再猜 API。
