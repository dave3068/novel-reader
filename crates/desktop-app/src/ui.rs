//! Slint UI 绑定：UI 定义的唯一来源是 `desktop/ui/app.slint`。
//!
//! `slint!` 宏按**相对本文件**的路径解析 `../../desktop/ui/app.slint`，因此不存在
//! 「内联副本 + 文件副本」两份定义；`scripts/verify-desktop-scope.py` 还会禁止
//! `crates/desktop-app/` 下出现任何 `.slint` 文件。
//!
//! 本模块是唯一的双向通道：
//!
//! - **Rust → Slint**：`apply_layout_metrics` / `apply_palette`（版式与配色令牌注入）与
//!   [`apply_snapshot`]（状态投影）只写 Slint 属性，不在 UI 里保留任何业务状态；
//! - **Slint → Rust**：回调只上报意图（序号/键/增量/id），页面语义与业务判断全部回到
//!   `app_state`、`settings`、`shelf_ops` 与冻结核心；后台结果经 `bridge` 回到 UI 线程后再投影；
//! - 程序化驱动（`NR_*` 环境变量）走与界面回调**同一批函数**，不另建一条旁路。
//!
//! v0.2.0（设计 `docs/design/novel-reader-desktop-redesign.md`）：书架表格/卡片与搜索排序、
//! 阅读页工具条 + 进度条跳转、覆盖式目录/书签面板（含搜索与行内确认）、选项/快捷键/确认
//! 弹窗、Toast、沉浸自动隐藏工具条。

slint::slint! {
    // `UiMetrics` / `Skin` / `Screens` 是 `app.slint` 中的全局单例，必须显式 export
    // 才能在 Rust 侧以 `ui.global::<UiMetrics>()` / `Screens.shelf` 引用。
    export { AppWindow, BookRow, CategoryRow as CategoryRowSlint, ChoiceRow, HistoryGroupHead as HistoryGroupHeadSlint, HistoryRow as HistoryRowSlint, MarkRow, OrganizeRow as OrganizeRowSlint, Screens, SettingsRow, ShortcutEntry, Skin, StepRow, TocRow, UiMetrics } from "../../desktop/ui/app.slint";
}

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use reading_storage::Storage;
use slint::{ModelRc, VecModel};

use crate::app_state::{
    self, AppState, ChoiceRow as ChoiceRowData, ImportView, OrganizeRowView, Screen,
    ShortcutEntryView, StepRowView, TocRow as TocRowData, UiSnapshot,
};
use crate::bookmarks;
use crate::bridge::{JobChannel, SlintEventLoopExecutor, UiBridge};
use crate::chapters::{self, ChapterToc};
use crate::import::{self, FilePicker};
use crate::input::{self, PageTurn};
use crate::layout::{self, LayoutMetrics};
use crate::pagination::{open_book, PageOutcome, ReaderRuntime};
use crate::progress::{self, ProgressTracker, SavedPosition};
use crate::reflow::{MappedViewport, PlatformFontMetrics};
use crate::settings::{self, GlobalSettings};
use crate::shelf;
use crate::shelf_ops;
use crate::source_status;

/// 启动页面环境变量（程序化验证用）：`shelf` / `reader` / `settings` / `importing` / `error`。
pub const START_SCREEN_ENV: &str = "NR_START_SCREEN";
/// 自动退出毫秒数（程序化验证用；未设置或 0 表示不自动退出）。
pub const EXIT_AFTER_MS_ENV: &str = "NR_EXIT_AFTER_MS";
/// 状态日志开关：`1` 时每次投影向 stdout 输出一行 `NR-STATE ...`。
pub const STATE_LOG_ENV: &str = "NR_STATE_LOG";
/// 阅读目标（程序化验证用）：书籍标识，或 `first` 表示书架第一本。
pub const READER_BOOK_ENV: &str = "NR_READER_BOOK";
/// 启动后自动翻页次数（正数向后、负数向前；DT3 分页证据用，**不**走用户入口）。
pub const READER_TURNS_ENV: &str = "NR_READER_TURNS";
/// 启动后设置字号（像素；程序化验证用，触发一次真实重排）。
pub const READER_FONT_ENV: &str = "NR_READER_FONT";
/// 启动后展开阅读工具条（`1`；程序化验证用，触发一次视口高度变化重排）。
pub const READER_MENU_ENV: &str = "NR_READER_MENU";
/// 启动后以**用户入口**翻页 n 页（正数向后、负数向前），并像用户一样保存进度（DT4）。
pub const UI_TURNS_ENV: &str = "NR_TURNS_UI";
/// 启动后跳转到章节序号（0 基；DT4）。
pub const CHAPTER_JUMP_ENV: &str = "NR_CHAPTER_JUMP";
/// 启动后新增书签（值为书签名；空值用默认名，DT4）。
pub const MARK_ADD_ENV: &str = "NR_MARK_ADD";
/// 启动后跳转到书签 id（DT4）。
pub const MARK_JUMP_ENV: &str = "NR_MARK_JUMP";
/// 启动后重命名书签（`id:新名称`，DT4）。
pub const MARK_RENAME_ENV: &str = "NR_MARK_RENAME";
/// 启动后删除书签（书签 id，DT4；走行内两段确认入口）。
pub const MARK_DELETE_ENV: &str = "NR_MARK_DELETE";
/// 启动后应用全局设置（`key=value,key=value`；同时持久化，DT4）。
pub const SETTINGS_SET_ENV: &str = "NR_SETTINGS_SET";
/// 启动后**手动覆盖内容编码**（值为编码展示名，如 `GBK`；与选项弹窗的「应用」同一入口）。
pub const ENCODING_SELECT_ENV: &str = "NR_ENCODING_SELECT";
/// 书架行「阅读」入口（值为书籍 id；与书架整行点击**同一函数**）。
pub const SHELF_OPEN_ENV: &str = "NR_SHELF_OPEN";

/// 分类：选中分类 id（V1.1；`NR_SHELF_OPEN_CATEGORY` 的同义入口，命名更贴切）。
///
/// 与界面「点分类行 → `shelf-category-select`」走**同一个回调**，
/// 避免出现「驱动能选中、界面点不动」的对等性缺口。
pub const SHELF_OPEN_CATEGORY_ENV: &str = "NR_SHELF_OPEN_CATEGORY";

/// 分类：新建（值 = `名称` 或 `父id:名称`，留空 = 当前选中分类下）。
pub const CATEGORY_ADD_ENV: &str = "NR_CATEGORY_ADD";

/// 分类：重命名（值 = `id:新名称`）。
pub const CATEGORY_RENAME_ENV: &str = "NR_CATEGORY_RENAME";

/// 分类：移动（值 = `id:目标id`，目标留空 = 根下）。
pub const CATEGORY_MOVE_ENV: &str = "NR_CATEGORY_MOVE";

/// 分类：删除（值 = `id:去向`，去向 ∈ `other:目标id` / `remove` / `root`；缺省=未选→应被拒）。
pub const CATEGORY_DELETE_ENV: &str = "NR_CATEGORY_DELETE";

/// 书籍：移动到分类（值 = `书籍id:分类id`，分类留空 = 未分类）。
pub const BOOK_MOVE_ENV: &str = "NR_BOOK_MOVE";
/// 全局阅读背景图：设置（V1.1；与界面设置页**同一写入路径**）。
///
/// 值 = `<源图片路径>[:fit][:scrim千分比]`，如
/// `NR_BACKGROUND_SET="/tmp/bg.png:cover:600"`；`fit` ∈ `cover`/`tile`/`center`。
pub const BACKGROUND_SET_ENV: &str = "NR_BACKGROUND_SET";

/// 全局阅读背景图：清除（V1.1；与界面「清除背景图」**同一路径**）。
pub const BACKGROUND_CLEAR_ENV: &str = "NR_BACKGROUND_CLEAR";

/// 自定义配色：设置基色（V1.1；与界面设置页**同一写入路径**）。
///
/// 值 = `<键>=<色值>`，键 ∈ `fg` / `bg` / `primary` / `accent` / `on`；
/// 色值 = `#RRGGBB`，留空 = 清除该项（回落内置）。
/// 例：`NR_THEME_SET="primary=#1890ff;on=1"`。
pub const THEME_SET_ENV: &str = "NR_THEME_SET";

/// 阅读历史：进入 / 返回书架（V1.1；与界面「最近阅读」按钮**同一回调**）。
pub const HISTORY_VIEW_ENV: &str = "NR_HISTORY_VIEW";

/// 阅读历史：清空全部流水（V1.1；走**同一个确认弹窗**，非直接删）。
pub const HISTORY_CLEAR_ENV: &str = "NR_HISTORY_CLEAR";

/// 批量导入并按目录名归类（V1.1；规格 R6）。
///
/// 值 = `<目录路径>` 或 `<目录路径>:yes`（按目录名归类，默认）
/// / `<目录路径>:no`（不归类，全部导入到当前分类）。
/// 勾选「记住」用 `<目录路径>:yes:remember`。
///
/// 与界面「批量导入…」按钮**共用** `open_organize_dialog` / `execute_organize_import`，
/// 不复制一份逻辑（门禁 [10] 的对等性要求）。
pub const IMPORT_ORGANIZE_ENV: &str = "NR_IMPORT_ORGANIZE";

/// 目录滚动条定位（`0..1` 比例；与界面滚动条**同一回调**）。
pub const TOC_SEEK_ENV: &str = "NR_TOC_SEEK";
/// 目录滚轮（逻辑像素 delta-y；与界面滚轮**同一回调**）。
pub const TOC_WHEEL_ENV: &str = "NR_TOC_WHEEL";
/// 目录行「跳转」（值为章节序号；与行点击**同一回调**）。
pub const TOC_JUMP_ENV: &str = "NR_TOC_JUMP";
/// 阅读进度条定位（`0..1` 比例；与界面进度条**同一回调**）。
pub const PROGRESS_SEEK_ENV: &str = "NR_PROGRESS_SEEK";
/// 启动后进入沉浸阅读（`1` = 进入；界面「沉浸阅读」按钮的等价入口）。
pub const IMMERSIVE_ENV: &str = "NR_IMMERSIVE";
/// 沉浸态顶部悬停（`1` = 悬停进入 / `0` = 悬停离开；界面顶部悬停区的等价入口）。
pub const IMMERSIVE_HOVER_ENV: &str = "NR_IMMERSIVE_HOVER";
/// 启动后保存一次进度（用户「保存进度」按钮的等价入口，DT4）。
pub const SAVE_PROGRESS_ENV: &str = "NR_SAVE_PROGRESS";
/// 展开面板（`toc` / `marks`；程序化验证用，DT4）。
pub const PANEL_ENV: &str = "NR_PANEL";
/// 面板搜索（目录 / 书签面板的搜索框文本；与界面输入**同一入口**）。
pub const PANEL_SEARCH_ENV: &str = "NR_PANEL_SEARCH";
/// 书架搜索（与界面搜索框**同一入口**）。
pub const SHELF_SEARCH_ENV: &str = "NR_SHELF_SEARCH";
/// 书架视图（`table` / `cards`；与界面视图切换**同一入口**）。
pub const SHELF_VIEW_ENV: &str = "NR_SHELF_VIEW";
/// 书架排序（`recent` / `title` / `imported`；与界面排序字段**同一入口**）。
pub const SHELF_SORT_ENV: &str = "NR_SHELF_SORT";
/// 展开行级菜单（行下标；与行尾「更多」**同一入口**）。
pub const SHELF_MENU_ENV: &str = "NR_SHELF_MENU";
/// 执行行级动作（`relink:id` / `rename:id` / `remove:id` / `purge:id`；与行级菜单**同一入口**）。
pub const SHELF_ACTION_ENV: &str = "NR_SHELF_ACTION";
/// 确认当前弹窗（`1` = 勾选项打开时确认；`0` = 勾选项关闭时确认）。
/// 浮层「选目标」驱动（`NR_DIALOG_TARGET=<0 基下标>`）。
///
/// 补此驱动的原因（2026-10-06）：浮层「**选目标 → 确认**」这一段此前**无程序化对等物**
/// ⇒ 端到端（点选真实分类再确认）不可自动验证。与界面 `target-picked(index)` 走**同一回调**。
/// 分类/书籍浮层「确认」驱动（`NR_CATEGORY_DIALOG_CONFIRM=1`）。
///
/// ⚠️ 与 `NR_DIALOG_CONFIRM` **不是同一个回调**：后者是通用确认（移出/彻底删除等，带勾选参数），
/// 本驱动走的是浮层自己的 `category-dialog-confirm()`（无参）—— 分类/书籍移动由它执行。
/// 实测教训：先前误用 `NR_DIALOG_CONFIRM` 驱动书籍移动，书籍**根本没被移动**（端到端 FAIL）。
///
/// 另注：`NR_CATEGORY_MOVE` 等驱动**直接调 `category_ops`**（只覆盖写入路径），
/// 不覆盖浮层交互；本驱动与 `NR_DIALOG_TARGET` 合起来才补齐「选目标 → 确认」这一段。
pub const CATEGORY_DIALOG_CONFIRM_ENV: &str = "NR_CATEGORY_DIALOG_CONFIRM";
/// 书架「导入 TXT」驱动（`NR_SHELF_IMPORT=1`）。
///
/// 与界面「导入 TXT」按钮**同一回调**（`on_shelf_import`）。配合 `NR_IMPORT_PATH`
/// （选择器变为静态、返回该路径）即可**无原生对话框**地跑完整导入链，
/// 从而验证「单文件导入归入当前分类」（设计稿 C7）—— 原生文件选择框无法自动化。
pub const SHELF_IMPORT_ENV: &str = "NR_SHELF_IMPORT";
/// 打开**分类移动浮层**（`NR_CATEGORY_MOVE_DIALOG=<分类id>`）。
///
/// 与分类行「…」→「移动」**走同一回调**（`category-menu-picked("category-move", id)`），
/// 不另写一份逻辑。配合 `NR_DIALOG_TARGET` + `NR_CATEGORY_DIALOG_CONFIRM`
/// 即可无鼠标地跑完「开浮层 → 选目标 → 确认」，从而验证「移回根」。
pub const CATEGORY_MOVE_DIALOG_ENV: &str = "NR_CATEGORY_MOVE_DIALOG";
pub const DIALOG_TARGET_ENV: &str = "NR_DIALOG_TARGET";
pub const DIALOG_CONFIRM_ENV: &str = "NR_DIALOG_CONFIRM";
/// 取消当前弹窗（`1`）。
pub const DIALOG_CANCEL_ENV: &str = "NR_DIALOG_CANCEL";
/// 打开快捷键说明弹窗（`1`；顶栏「?」的等价入口）。
pub const SHORTCUTS_ENV: &str = "NR_SHORTCUTS";
/// 启动后清理可重建索引（`1`；设置页「清理…」的等价入口，走确认弹窗）。
pub const CLEAR_INDEX_ENV: &str = "NR_CLEAR_INDEX";
/// 程序化验证（DT8）：按键序列（便携名称，逗号分隔；如 `page-down,page-up`）。
pub const KEY_EVENTS_ENV: &str = "NR_KEY_EVENTS";
/// 程序化验证（DT8）：滚轮增量序列（逻辑像素，逗号分隔；正值向下滚）。
pub const WHEEL_EVENTS_ENV: &str = "NR_WHEEL_EVENTS";
/// 程序化验证（DT8）：模拟「文本输入框持有焦点」（`1`），用于「输入框聚焦不翻页」负向用例。
pub const TEXT_FOCUS_ENV: &str = "NR_TEXT_FOCUS";
/// 首屏对齐延迟（毫秒）：窗口映射完成后才取正文区域尺寸与字体度量。
///
/// 取值需覆盖「窗口映射 → 窗口管理器套用首选尺寸（1200×800）」的时间窗；
/// 过早读取会拿到初始最小尺寸，导致首屏按错误尺寸分页（随后的
/// `viewport-changed` 会纠正，但首屏证据会失真）。
pub const STARTUP_ALIGN_MS: u64 = 600;
/// 目录面板一次显示的行数（界面不申请无限长列表）。
pub const TOC_WINDOW: usize = 12;
/// Toast 自动消失毫秒数。
pub const TOAST_MS: u64 = 3_000;
/// 沉浸态浮出工具条的淡出延迟（指针离开后；一次性定时器，不产生持续出帧）。
pub const FLOATING_HIDE_MS: u64 = 1_500;

/// 快捷键说明（tooltip 与快捷键面板的**同一来源**；`implemented=false` 为建议项）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutSpec {
    /// 动作名。
    pub action: &'static str,
    /// 按键。
    pub keys: &'static str,
    /// 是否已实现（未实现不得写进 tooltip）。
    pub implemented: bool,
}

/// 已实现：上一页。
pub const SHORTCUT_PREV: &str = "PageUp / ↑ / ←";
/// 已实现：下一页。
pub const SHORTCUT_NEXT: &str = "PageDown / ↓ / →";
/// 已实现：整页翻页。
pub const SHORTCUT_WHEEL: &str = "鼠标滚轮";
/// 已实现：退出沉浸。
pub const SHORTCUT_ESCAPE: &str = "Esc";
/// 已实现：切换沉浸阅读（进入 / 退出；与 Esc 同一入口）。
pub const SHORTCUT_IMMERSIVE: &str = "F11";

/// 快捷键清单（只承诺核心已实现的按键；建议项如实标注）。
pub const SHORTCUTS: &[ShortcutSpec] = &[
    ShortcutSpec {
        action: "上一页",
        keys: SHORTCUT_PREV,
        implemented: true,
    },
    ShortcutSpec {
        action: "下一页",
        keys: SHORTCUT_NEXT,
        implemented: true,
    },
    ShortcutSpec {
        action: "整页翻页",
        keys: SHORTCUT_WHEEL,
        implemented: true,
    },
    ShortcutSpec {
        action: "退出沉浸",
        keys: SHORTCUT_ESCAPE,
        implemented: true,
    },
    ShortcutSpec {
        action: "切换沉浸阅读",
        keys: SHORTCUT_IMMERSIVE,
        implemented: true,
    },
    ShortcutSpec {
        action: "目录",
        keys: "T",
        implemented: false,
    },
    ShortcutSpec {
        action: "书签",
        keys: "B",
        implemented: false,
    },
    ShortcutSpec {
        action: "保存进度",
        keys: "Ctrl+S",
        implemented: false,
    },
];

/// 阅读会话：分页运行时 + 章节目录（章节/进度/书签都挂在这里）。
struct ReadingSession {
    runtime: ReaderRuntime,
    toc: ChapterToc,
}

impl ReadingSession {
    /// 当前页起始字节（未分页时为 `None`）。
    fn current_page_start(&self) -> Option<u64> {
        self.runtime.page().map(|page| page.start_byte)
    }

    /// 当前章节序号（区间判定由核心给出）。
    fn current_chapter(&self) -> u32 {
        match self.current_page_start() {
            Some(offset) => self.toc.sequence_at_offset(offset),
            None => 0,
        }
    }

    /// 章节标签（「第 N/M 章 · 标题」；文案由 Rust 生成）。
    fn chapter_label(&self) -> String {
        let current = self.current_chapter();
        let total = self.toc.len();
        let title = self.toc.title_at(current);
        format!("第 {}/{} 章 · {title}", current + 1, total.max(1))
    }

    /// 工具条居中标题（「书名 · 章节」；文案由 Rust 生成）。
    fn heading(&self) -> String {
        format!("{} · {}", self.runtime.book().title, self.chapter_label())
    }

    /// 正文列几何（**页面局部坐标**；测量与渲染同口径）。
    ///
    /// 说明：测量侧（`layout_signature`）用 `text_column` 的宽度断行；渲染侧直接用本函数
    /// 的结果定位，因此不存在「测量宽度与渲染宽度不一致」的空间。
    fn column_geometry(&self) -> (u32, u32, u32, u32) {
        let metrics = self.runtime.layout_metrics();
        let viewport = self.runtime.viewport();
        let area = metrics.content_area(viewport.width, viewport.height, self.runtime.menu_open());
        let column = metrics.text_column(&area, self.runtime.typography().font_size_px());
        let y_local = column.y.saturating_sub(metrics.top_bar_height);
        (column.x, y_local, column.width, column.height)
    }

    /// 跳转到字节偏移（章节跳转 / 书签跳转 / 进度恢复 / 进度条跳转共用）。
    fn jump_to(&mut self, byte_offset: u64) -> PageOutcome {
        self.runtime.goto_byte(byte_offset)
    }
}

fn state_log_enabled() -> bool {
    static FLAG: OnceLock<bool> = OnceLock::new();
    *FLAG.get_or_init(|| {
        matches!(
            std::env::var(STATE_LOG_ENV).as_deref(),
            Ok("1") | Ok("true") | Ok("yes")
        )
    })
}

/// 输出一行结构化证据（仅在 `NR_STATE_LOG=1` 时）。
fn log_line(line: &str) {
    if state_log_enabled() {
        println!("{line}");
        let _ = std::io::stdout().flush();
    }
}

/// 取锁（中毒时也继续，避免把一次 panic 变成永久卡死）。
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 启动页面（未设置/非法时返回 `None`，由调用方保留默认书架页）。
fn start_screen_from_env() -> Option<Screen> {
    let value = std::env::var(START_SCREEN_ENV).ok()?;
    Screen::ALL
        .into_iter()
        .find(|screen| screen.slint_name() == value.trim())
}

fn exit_after_ms_from_env() -> Option<u64> {
    let value = std::env::var(EXIT_AFTER_MS_ENV).ok()?;
    value.trim().parse::<u64>().ok().filter(|ms| *ms > 0)
}

/// 把版式常量注入 Slint：数值唯一来源是 [`LayoutMetrics`]（`layout.rs`）。
///
/// 顺序与 `desktop/ui/app.slint` 的 `UiMetrics` 声明一致，字段集合由
/// `tests/layout_constants.rs::layout_constants_single_source` 核对。
/// 正文留白覆盖（用户设置；`None` = 用版式常量）。
///
/// 为什么是「覆盖」而不是新增 `LayoutMetrics` 字段：用户设置**不是版式常量**，
/// 放进 `LayoutMetrics` 会污染「版式常量单一来源」契约（`tests/layout_constants.rs` 强制
/// 「新增常量须同步四处」）。故这里只做**投影层的覆盖**，`content_padding_*` 四档断点选档逻辑保持不变。
///
/// **默认值对齐**：调用方须把「未设置」映射成 `None`，此时行为与引入本覆盖前**逐像素一致**
/// （用 `LayoutMetrics` 原有的 48/32/64/24 四档）。
#[derive(Debug, Clone, Copy, Default)]
pub struct ReaderMargins {
    /// 左右边距（像素）；`None` = 跟随断点选档。
    pub x: Option<u32>,
    /// 上下边距（像素）；`None` = 跟随断点选档。
    pub y: Option<u32>,
}

pub fn apply_layout_metrics(ui: &AppWindow, metrics: &LayoutMetrics) {
    apply_layout_metrics_with_margins(ui, metrics, ReaderMargins::default());
}

/// 同 [`apply_layout_metrics`]，但带用户留白覆盖（设置页的「左右/上下边距」）。
pub fn apply_layout_metrics_with_margins(
    ui: &AppWindow,
    metrics: &LayoutMetrics,
    margins: ReaderMargins,
) {
    let globals = ui.global::<UiMetrics>();
    globals.set_top_bar_height(metrics.top_bar_height as f32);
    globals.set_toolbar_height(metrics.toolbar_height as f32);
    globals.set_toolbar_height_compact(metrics.toolbar_height_compact as f32);
    globals.set_collapsed_toolbar_height(metrics.collapsed_toolbar_height as f32);
    globals.set_floating_toolbar_height(metrics.floating_toolbar_height as f32);
    globals.set_status_bar_height(metrics.status_bar_height as f32);
    globals.set_progress_bar_height(metrics.progress_bar_height as f32);
    globals.set_progress_bar_hover_height(metrics.progress_bar_hover_height as f32);
    // 正文留白：用户覆盖**四档全替换**（含宽屏/紧凑档）——若只覆盖基线档，
    // 宽屏窗口会仍用 64，用户拖滑杆却「看起来没反应」。未设置时逐项回落到版式常量。
    globals.set_content_padding_h(margins.x.unwrap_or(metrics.content_padding_h) as f32);
    globals.set_content_padding_v(margins.y.unwrap_or(metrics.content_padding_v) as f32);
    globals.set_content_padding_h_wide(margins.x.unwrap_or(metrics.content_padding_h_wide) as f32);
    globals
        .set_content_padding_compact(margins.x.unwrap_or(metrics.content_padding_compact) as f32);
    globals.set_breakpoint_wide(metrics.breakpoint_wide as f32);
    globals.set_breakpoint_compact(metrics.breakpoint_compact as f32);
    globals.set_breakpoint_tight(metrics.breakpoint_tight as f32);
    globals.set_breakpoint_narrow(metrics.breakpoint_narrow as f32);
    globals.set_default_window_width(metrics.default_window_width as f32);
    globals.set_default_window_height(metrics.default_window_height as f32);
    globals.set_min_window_width(metrics.min_window_width as f32);
    globals.set_min_window_height(metrics.min_window_height as f32);
    globals.set_title_font_size(metrics.title_font_size as f32);
    globals.set_heading_font_size(metrics.heading_font_size as f32);
    globals.set_body_font_size(metrics.body_font_size as f32);
    globals.set_ui_font_size(metrics.ui_font_size as f32);
    globals.set_label_font_size(metrics.label_font_size as f32);
    globals.set_caption_font_size(metrics.caption_font_size as f32);
    globals.set_mono_font_size(metrics.mono_font_size as f32);
    globals.set_tag_font_size(metrics.tag_font_size as f32);
    globals.set_nav_tab_min_width(metrics.nav_tab_min_width as f32);
    globals.set_nav_tab_height(metrics.nav_tab_height as f32);
    globals.set_nav_indicator_height(metrics.nav_indicator_height as f32);
    globals.set_icon_button_size(metrics.icon_button_size as f32);
    globals.set_icon_button_compact_size(metrics.icon_button_compact_size as f32);
    globals.set_button_height(metrics.button_height as f32);
    globals.set_button_height_compact(metrics.button_height_compact as f32);
    globals.set_focus_ring_width(metrics.focus_ring_width as f32);
    globals.set_search_field_width(metrics.search_field_width as f32);
    globals.set_sort_field_width(metrics.sort_field_width as f32);
    globals.set_tag_height(metrics.tag_height as f32);
    globals.set_switch_width(metrics.switch_width as f32);
    globals.set_switch_height(metrics.switch_height as f32);
    globals.set_radio_size(metrics.radio_size as f32);
    globals.set_slider_handle_size(metrics.slider_handle_size as f32);
    globals.set_slider_track_height(metrics.slider_track_height as f32);
    globals.set_list_row_height(metrics.list_row_height as f32);
    globals.set_table_row_height(metrics.table_row_height as f32);
    globals.set_table_header_height(metrics.table_header_height as f32);
    globals.set_column_status_width(metrics.column_status_width as f32);
    globals.set_column_progress_width(metrics.column_progress_width as f32);
    globals.set_column_recent_width(metrics.column_recent_width as f32);
    globals.set_column_actions_width(metrics.column_actions_width as f32);
    globals.set_page_header_height(metrics.page_header_height as f32);
    globals.set_panel_header_height(metrics.panel_header_height as f32);
    globals.set_panel_hint_height(metrics.panel_hint_height as f32);
    // 分类侧栏（V1.1）。
    globals.set_sidebar_width(metrics.sidebar_width as f32);
    globals.set_sidebar_head_height(metrics.sidebar_head_height as f32);
    globals.set_sidebar_hint_height(metrics.sidebar_hint_height as f32);
    globals.set_sidebar_row_height(metrics.sidebar_row_height as f32);
    globals.set_sidebar_indent(metrics.sidebar_indent as f32);
    globals.set_tree_arrow_size(metrics.tree_arrow_size as f32);
    globals.set_sidebar_collapsed_width(metrics.sidebar_collapsed_width as f32);
    // 阅读历史（V1.1）。
    globals.set_history_row_height(metrics.history_row_height as f32);
    globals.set_history_group_head_height(metrics.history_group_head_height as f32);
    globals.set_history_time_width(metrics.history_time_width as f32);
    globals.set_history_position_width(metrics.history_position_width as f32);
    globals.set_history_kind_width(metrics.history_kind_width as f32);
    // 基色色块（V1.1 取色器）。
    globals.set_swatch_size(metrics.swatch_size as f32);
    globals.set_scrollbar_width(metrics.scrollbar_width as f32);
    globals.set_scrollbar_gutter(metrics.scrollbar_gutter as f32);
    globals.set_scrollbar_min_handle(metrics.scrollbar_min_handle as f32);
    globals.set_toast_radius(metrics.toast_radius as f32);
    globals.set_toast_width(metrics.toast_width as f32);
    globals.set_toast_height(metrics.toast_height as f32);
    globals.set_modal_width_confirm(metrics.modal_width_confirm as f32);
    globals.set_modal_width_settings(metrics.modal_width_settings as f32);
    globals.set_card_width(metrics.card_width as f32);
    globals.set_card_height(metrics.card_height as f32);
    globals.set_cover_size(metrics.cover_size as f32);
    globals.set_empty_icon_size(metrics.empty_icon_size as f32);
    globals.set_space_2(metrics.space_2 as f32);
    globals.set_space_4(metrics.space_4 as f32);
    globals.set_space_8(metrics.space_8 as f32);
    globals.set_space_12(metrics.space_12 as f32);
    globals.set_space_16(metrics.space_16 as f32);
    globals.set_space_24(metrics.space_24 as f32);
    globals.set_space_32(metrics.space_32 as f32);
    globals.set_space_48(metrics.space_48 as f32);
    globals.set_hairline(metrics.hairline as f32);
    globals.set_brand_font_size(metrics.brand_font_size as f32);
    globals.set_icon_size(metrics.icon_size as f32);
    globals.set_cover_font_size(metrics.cover_font_size as f32);
    globals.set_card_title_font_size(metrics.card_title_font_size as f32);
    globals.set_search_field_panel_width(metrics.search_field_panel_width as f32);
}

/// 把配色令牌注入 Slint（按当前主题选择明/暗一套；`Skin` 的属性集合与
/// `layout.rs::PALETTE_FIELDS` 一致，由 `tests/layout_constants.rs` 核对）。
pub fn apply_palette(ui: &AppWindow, dark: bool) {
    let globals = ui.global::<Skin>();
    for field in layout::PALETTE_FIELDS {
        let (r, g, b, a) = if dark {
            field.value.dark
        } else {
            field.value.light
        };
        let color = slint::Color::from_argb_u8(a, r, g, b);
        match field.slint_name {
            "background" => globals.set_background(color),
            "layer-01" => globals.set_layer_01(color),
            "layer-02" => globals.set_layer_02(color),
            "row-hover" => globals.set_row_hover(color),
            "field-01" => globals.set_field_01(color),
            "border-subtle" => globals.set_border_subtle(color),
            "border-strong" => globals.set_border_strong(color),
            "text-primary" => globals.set_text_primary(color),
            "text-secondary" => globals.set_text_secondary(color),
            "text-placeholder" => globals.set_text_placeholder(color),
            "text-disabled" => globals.set_text_disabled(color),
            "primary" => globals.set_primary(color),
            "primary-hover" => globals.set_primary_hover(color),
            "primary-pressed" => globals.set_primary_pressed(color),
            "primary-soft" => globals.set_primary_soft(color),
            "primary-border" => globals.set_primary_border(color),
            "primary-strong" => globals.set_primary_strong(color),
            "on-primary" => globals.set_on_primary(color),
            "focus" => globals.set_focus(color),
            "header" => globals.set_header(color),
            "header-text" => globals.set_header_text(color),
            "header-hover" => globals.set_header_hover(color),
            "support-success" => globals.set_support_success(color),
            "success-soft" => globals.set_success_soft(color),
            "support-warning" => globals.set_support_warning(color),
            "warning-soft" => globals.set_warning_soft(color),
            "support-error" => globals.set_support_error(color),
            "error-soft" => globals.set_error_soft(color),
            "scrollbar-track" => globals.set_scrollbar_track(color),
            "scrollbar-handle" => globals.set_scrollbar_handle(color),
            "control-track" => globals.set_control_track(color),
            "disabled-bg" => globals.set_disabled_bg(color),
            "disabled-border" => globals.set_disabled_border(color),
            "disabled-text" => globals.set_disabled_text(color),
            "overlay" => globals.set_overlay(color),
            "toast-bg" => globals.set_toast_bg(color),
            "toast-text" => globals.set_toast_text(color),
            "reading-text" => globals.set_reading_text(color),
            "cover-bg" => globals.set_cover_bg(color),
            _ => {}
        }
    }
}

/// 在内置配色之上叠加**派生配色**（V1.1；规格 R10）。
///
/// 口径：**内置明/暗是底，派生值只覆盖其上**。这样：
/// - 用户没启用自定义配色时，走的是原 `apply_palette` 路径（行为零变化）；
/// - 启用后只替换 40 个令牌里派生得出的一部分，其余仍用内置值。
///
/// `derived` 为 `None` 时等价于内置（便于「禁用自定义配色」直接复用本函数）。
pub fn apply_palette_with(
    ui: &AppWindow,
    dark: bool,
    derived: Option<&crate::theme_derive::DerivedPalette>,
) {
    let globals = ui.global::<Skin>();
    for field in layout::PALETTE_FIELDS {
        // 优先级：派生值 > 内置值。
        let rgba: (u8, u8, u8, u8) = derived
            .and_then(|palette| {
                if dark {
                    palette.dark_of(field.slint_name)
                } else {
                    palette.light_of(field.slint_name)
                }
            })
            .map(|value| (value[0], value[1], value[2], value[3]))
            .unwrap_or(if dark {
                field.value.dark
            } else {
                field.value.light
            });
        let color = slint::Color::from_argb_u8(rgba.3, rgba.0, rgba.1, rgba.2);
        match field.slint_name {
            "background" => globals.set_background(color),
            "layer-01" => globals.set_layer_01(color),
            "layer-02" => globals.set_layer_02(color),
            "row-hover" => globals.set_row_hover(color),
            "field-01" => globals.set_field_01(color),
            "border-subtle" => globals.set_border_subtle(color),
            "border-strong" => globals.set_border_strong(color),
            "text-primary" => globals.set_text_primary(color),
            "text-secondary" => globals.set_text_secondary(color),
            "text-placeholder" => globals.set_text_placeholder(color),
            "text-disabled" => globals.set_text_disabled(color),
            "primary" => globals.set_primary(color),
            "primary-hover" => globals.set_primary_hover(color),
            "primary-pressed" => globals.set_primary_pressed(color),
            "primary-soft" => globals.set_primary_soft(color),
            "primary-border" => globals.set_primary_border(color),
            "primary-strong" => globals.set_primary_strong(color),
            "on-primary" => globals.set_on_primary(color),
            "focus" => globals.set_focus(color),
            "header" => globals.set_header(color),
            "header-text" => globals.set_header_text(color),
            "header-hover" => globals.set_header_hover(color),
            "support-success" => globals.set_support_success(color),
            "success-soft" => globals.set_success_soft(color),
            "support-warning" => globals.set_support_warning(color),
            "warning-soft" => globals.set_warning_soft(color),
            "support-error" => globals.set_support_error(color),
            "error-soft" => globals.set_error_soft(color),
            "scrollbar-track" => globals.set_scrollbar_track(color),
            "scrollbar-handle" => globals.set_scrollbar_handle(color),
            "control-track" => globals.set_control_track(color),
            "disabled-bg" => globals.set_disabled_bg(color),
            "disabled-border" => globals.set_disabled_border(color),
            "disabled-text" => globals.set_disabled_text(color),
            "overlay" => globals.set_overlay(color),
            "toast-bg" => globals.set_toast_bg(color),
            "toast-text" => globals.set_toast_text(color),
            "reading-text" => globals.set_reading_text(color),
            "cover-bg" => globals.set_cover_bg(color),
            _ => {}
        }
    }
}

/// 读回当前自定义配色并注入（V1.1）。
///
/// - 无记录 / `enabled = false` → 走内置（返回 `Ok(None)`）；
/// - 有记录 → 派生并叠加（返回派生的对比度报告，供设置页显示读数）。
pub fn apply_custom_theme(
    ui: &AppWindow,
    db_path: &Path,
    dark: bool,
) -> Result<Option<crate::theme_derive::ContrastReport>, String> {
    let Some(theme) = reading_storage::theme::load_custom_theme_from_db(db_path)? else {
        apply_palette(ui, dark);
        return Ok(None);
    };
    if !theme.enabled {
        apply_palette(ui, dark);
        return Ok(None);
    }
    let (derived, report) = crate::theme_derive::derive_from_theme(&theme);
    apply_palette_with(ui, dark, Some(&derived));
    Ok(Some(report))
}

/// V1.1：选择一张背景图（复制到数据目录并启用）。
fn pick_background(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    settings_slot: &Arc<Mutex<GlobalSettings>>,
    picker: &Arc<dyn FilePicker>,
    db_path: &Path,
) {
    let picked = match picker.pick_image() {
        Ok(Some(path)) => path,
        // 用户取消：**零改动**。
        Ok(None) => return,
        Err(error) => {
            set_status_text(ui, state, "背景图", &error.to_string());
            return;
        }
    };
    match crate::background_ops::install(db_path, &picked, None, None, import::now_unix()) {
        Ok(view) => {
            if let Ok(fresh) = settings::load(db_path) {
                *lock(settings_slot) = fresh;
            }
            refresh_background_ui(ui, state, db_path);
            // 只显示**文件名**（不暴露用户原图完整路径）。
            let name = view
                .path
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default();
            set_status_text(
                ui,
                state,
                "背景图",
                &format!("已设置背景图「{name}」（已复制到应用数据目录，原图未改动）"),
            );
        }
        Err(message) => set_status_text(ui, state, "背景图", &message),
    }
}

/// V1.1：把当前背景投影到阅读页属性。
///
/// 读失败**不打断阅读**（回落纯色），只在状态栏如实回报一次。
pub fn refresh_background_ui(ui: &AppWindow, state: &Arc<Mutex<AppState>>, db_path: &Path) {
    match crate::background_ops::load(db_path) {
        Ok(view) => {
            ui.set_reader_background_set(view.path.is_some());
            ui.set_reader_background_fit(view.fit_mode.as_i64() as i32);
            // 遮罩用 alpha 表达（界面不换算千分比）。
            ui.set_reader_background_scrim(view.scrim_alpha as i32);
            // 图片由 Rust 加载后注入（**路径不进界面**；加载失败回落纯色）。
            //
            // 用 Slint 自带的 `Image::load_from_path`（PNG/JPEG 解码由
            // Slint 的后端负责，本仓库**不引入图像解码依赖**）。
            if let Some(path) = view.path.as_ref() {
                match slint::Image::load_from_path(path) {
                    Ok(image) => ui.set_reader_background_image(image),
                    Err(error) => {
                        // 加载失败：**关掉背景**并记日志（不留空白页）。
                        ui.set_reader_background_set(false);
                        log_line(&format!(
                            "NR-BG image=0 detail=load-failed path={} err={error}",
                            path.display()
                        ));
                    }
                }
            } else {
                ui.set_reader_background_set(false);
            }
        }
        Err(message) => {
            // 读失败：显式关掉背景并如实回报，不让界面停留在陈旧值。
            ui.set_reader_background_set(false);
            ui.set_reader_background_fit(0);
            ui.set_reader_background_scrim(0);
            set_status_text(ui, state, "背景图", &format!("读取背景设置失败：{message}"));
        }
    }
}

/// V1.1：该设置键是否是「自定义配色基色」之一。
pub fn is_custom_theme_base_key(key: &str) -> bool {
    matches!(
        key,
        settings::KEY_BASE_FOREGROUND
            | settings::KEY_BASE_BACKGROUND
            | settings::KEY_BASE_PRIMARY
            | settings::KEY_BASE_ACCENT
    )
}

/// V1.1：写入一个基色（**读-改-写**单行记录）。
///
/// - 空串 = **清除该项**（回落内置值），不是写入空颜色；
/// - 非法 `#RRGGBB` 在此拒绝（校验在 Rust；界面只转发文本）。
pub fn write_theme_base(db_path: &Path, key: &str, value: &str) -> Result<(), String> {
    let mut storage = reading_storage::Storage::open(db_path).map_err(|e| e.to_string())?;
    storage.migrate().map_err(|e| e.to_string())?;
    let current = reading_storage::theme::load_custom_theme(storage.conn())
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    let trimmed = value.trim();
    let slot = if trimmed.is_empty() {
        None
    } else {
        if !settings::is_hex_color(trimmed) {
            return Err(format!(
                "`{trimmed}` 不是合法颜色（应为 #RRGGBB）；已保留原值"
            ));
        }
        Some(trimmed.to_ascii_lowercase())
    };
    let mut next = current.clone();
    match key {
        settings::KEY_BASE_FOREGROUND => next.base.foreground = slot,
        settings::KEY_BASE_BACKGROUND => next.base.background = slot,
        settings::KEY_BASE_PRIMARY => next.base.primary = slot,
        settings::KEY_BASE_ACCENT => next.base.accent = slot,
        _ => return Err(format!("未知的配色字段 {key}")),
    }
    // `enabled` 沿用原值：是否启用是**用户显式选择**，改基色不该替他打开。
    reading_storage::theme::save_custom_theme(storage.conn(), &next, import::now_unix())
        .map_err(|e| e.to_string())
}

/// V1.1：切换「启用自定义配色」（V1.1）。
///
/// 关闭时**保留基色**（只把 `enabled` 置 false）—— 用户下次开启不必重选。
pub fn write_theme_enabled(db_path: &Path, enabled: bool) -> Result<(), String> {
    let mut storage = reading_storage::Storage::open(db_path).map_err(|e| e.to_string())?;
    storage.migrate().map_err(|e| e.to_string())?;
    let mut theme = reading_storage::theme::load_custom_theme(storage.conn())
        .map_err(|e| e.to_string())?
        .unwrap_or_default();
    theme.enabled = enabled;
    reading_storage::theme::save_custom_theme(storage.conn(), &theme, import::now_unix())
        .map_err(|e| e.to_string())
}

/// 一次状态投影：把 [`UiSnapshot`] 写入 Slint 属性（UI 不持有业务状态）。
pub fn apply_snapshot(ui: &AppWindow, snapshot: &UiSnapshot) {
    ui.set_current_screen(snapshot.screen.index());
    ui.set_app_version(snapshot.app_version.as_str().into());
    ui.set_theme_dark(snapshot.theme_dark);
    ui.set_status_text(snapshot.status_text.as_str().into());
    ui.set_placeholder_status(snapshot.placeholder_status.as_str().into());

    // ---- 状态栏 ----
    ui.set_status_chapter(snapshot.reader.chapter_label.as_str().into());
    ui.set_status_page(snapshot.reader.page_label.as_str().into());
    ui.set_status_percent(snapshot.reader.progress_percent.as_str().into());
    ui.set_status_meta(snapshot.reader.encoding_name.as_str().into());
    ui.set_status_reflow(snapshot.reader.reflow_status.as_str().into());

    // ---- 阅读页 ----
    ui.set_reader_heading(snapshot.reader.heading.as_str().into());
    ui.set_reader_toolbar_open(snapshot.reader.toolbar_open);
    ui.set_reader_immersive(snapshot.reader.immersive);
    ui.set_reader_floating_toolbar(snapshot.reader.floating_toolbar);
    ui.set_reader_gesture_mode(snapshot.reader.gesture_mode);
    let page_lines: Vec<slint::SharedString> = snapshot
        .reader
        .page_text
        .split('\n')
        .map(|line| line.into())
        .collect();
    ui.set_reader_page_lines(ModelRc::new(VecModel::from(page_lines)));
    ui.set_reader_column_x(snapshot.reader.column_x as f32);
    ui.set_reader_column_y(snapshot.reader.column_y as f32);
    ui.set_reader_column_width(snapshot.reader.column_width as f32);
    ui.set_reader_column_height(snapshot.reader.column_height as f32);
    ui.set_reader_progress_permille(snapshot.reader.progress_permille as i32);
    ui.set_reader_shortcut_prev(SHORTCUT_PREV.into());
    ui.set_reader_shortcut_next(SHORTCUT_NEXT.into());
    ui.set_reader_shortcut_immersive(
        format!("{} / {}", SHORTCUT_ESCAPE, SHORTCUT_IMMERSIVE).into(),
    );
    // 目录面板
    ui.set_reader_toc_open(snapshot.reader.toc_open);
    let toc_rows: Vec<TocRow> = snapshot
        .reader
        .toc_rows
        .iter()
        .map(|row| TocRow {
            sequence: row.sequence.as_str().into(),
            title: row.title.as_str().into(),
            meta: row.meta.as_str().into(),
            current: row.current,
        })
        .collect();
    ui.set_reader_toc_rows(ModelRc::new(VecModel::from(toc_rows)));
    ui.set_reader_toc_ratio(snapshot.reader.toc_ratio_permille as f32 / 1_000.0);
    ui.set_reader_toc_handle_ratio(snapshot.reader.toc_handle_permille as f32 / 1_000.0);
    ui.set_reader_toc_count(snapshot.reader.toc_count_label.as_str().into());
    ui.set_reader_toc_readout(snapshot.reader.toc_readout.as_str().into());
    ui.set_reader_toc_search(snapshot.reader.toc_search.as_str().into());
    // 书签面板
    ui.set_reader_marks_open(snapshot.reader.marks_open);
    let mark_rows: Vec<MarkRow> = snapshot
        .reader
        .mark_rows
        .iter()
        .map(|row| MarkRow {
            id: row.id.as_str().into(),
            chapter: row.chapter.as_str().into(),
            title: row.title.as_str().into(),
            position_label: row.position_label.as_str().into(),
            current_chapter: row.current_chapter,
            selected: row.selected,
            delete_pending: row.delete_pending,
        })
        .collect();
    ui.set_reader_mark_rows(ModelRc::new(VecModel::from(mark_rows)));
    ui.set_reader_mark_count(snapshot.reader.mark_count_label.as_str().into());
    ui.set_reader_mark_readout(snapshot.reader.mark_readout.as_str().into());
    ui.set_reader_rename_text(snapshot.reader.mark_rename_text.as_str().into());
    ui.set_reader_mark_search(snapshot.reader.mark_search.as_str().into());

    // ---- 弹窗 ----
    ui.set_dialog(snapshot.dialog.kind);
    ui.set_confirm_title(snapshot.dialog.confirm_title.as_str().into());
    ui.set_confirm_body(snapshot.dialog.confirm_body.as_str().into());
    ui.set_confirm_note(snapshot.dialog.confirm_note.as_str().into());
    ui.set_confirm_checkbox_label(snapshot.dialog.confirm_checkbox_label.as_str().into());
    ui.set_confirm_label(snapshot.dialog.confirm_label.as_str().into());
    ui.set_confirm_danger(snapshot.dialog.confirm_danger);
    ui.set_choice_title(snapshot.dialog.choice_title.as_str().into());
    ui.set_choice_meta(snapshot.dialog.choice_meta.as_str().into());
    let choice_rows: Vec<ChoiceRow> = snapshot
        .dialog
        .choice_rows
        .iter()
        .map(|row| ChoiceRow {
            name: row.name.as_str().into(),
            current: row.current,
            enabled: row.enabled,
        })
        .collect();
    ui.set_choice_rows(ModelRc::new(VecModel::from(choice_rows)));
    ui.set_choice_current_index(snapshot.dialog.choice_current_index);
    let shortcut_rows: Vec<ShortcutEntry> = snapshot
        .dialog
        .shortcuts
        .iter()
        .map(|row| ShortcutEntry {
            action: row.action.as_str().into(),
            keys: row.keys.as_str().into(),
            available: row.available,
        })
        .collect();
    ui.set_shortcut_rows(ModelRc::new(VecModel::from(shortcut_rows)));
    ui.set_rename_title(snapshot.dialog.rename_title.as_str().into());
    ui.set_rename_value(snapshot.dialog.rename_value.as_str().into());

    // ---- Toast ----
    ui.set_toast_visible(snapshot.toast.visible);
    ui.set_toast_text(snapshot.toast.text.as_str().into());
    ui.set_toast_action(snapshot.toast.action_label.as_str().into());

    // ---- 书架 ----
    let book_rows: Vec<BookRow> = snapshot
        .shelf
        .rows
        .iter()
        .map(|row| BookRow {
            id: row.id.as_str().into(),
            title: row.title.as_str().into(),
            initial: row.initial.as_str().into(),
            meta: row.meta.as_str().into(),
            status: row.status.as_str().into(),
            status_tone: row.status_tone,
            progress: row.progress.as_str().into(),
            percent: row.percent,
            recent: row.recent.as_str().into(),
            needs_relink: row.needs_relink,
            can_open: row.can_open,
        })
        .collect();
    ui.set_book_rows(ModelRc::new(VecModel::from(book_rows)));
    ui.set_shelf_empty(snapshot.shelf.empty);
    ui.set_shelf_empty_title(snapshot.shelf.empty_title.as_str().into());
    ui.set_shelf_empty_desc(snapshot.shelf.empty_desc.as_str().into());
    let empty_notes: Vec<slint::SharedString> = snapshot
        .shelf
        .empty_notes
        .iter()
        .map(|note| note.as_str().into())
        .collect();
    ui.set_shelf_empty_notes(ModelRc::new(VecModel::from(empty_notes)));
    ui.set_shelf_view(snapshot.shelf.view);
    ui.set_shelf_search(snapshot.shelf.search.as_str().into());
    ui.set_shelf_sort_value(snapshot.shelf.sort_label.as_str().into());
    ui.set_shelf_sort_current(snapshot.shelf.sort_index);
    ui.set_shelf_count(snapshot.shelf.count_label.as_str().into());
    ui.set_shelf_scope(snapshot.shelf.scope_label.as_str().into());
    ui.set_shelf_notice(snapshot.shelf.notice);
    ui.set_shelf_notice_title(snapshot.shelf.notice_title.as_str().into());
    ui.set_shelf_notice_body(snapshot.shelf.notice_body.as_str().into());
    ui.set_shelf_menu_index(snapshot.shelf.menu_index);
    // 分类侧栏（V1.1）：行投影由 Rust 给出；界面只按 depth 缩进、按 selected/expanded 上色。
    let category_rows: ModelRc<CategoryRowSlint> = ModelRc::new(VecModel::from(
        snapshot
            .shelf
            .categories
            .iter()
            .map(|row| CategoryRowSlint {
                id: row.id.as_str().into(),
                name: row.name.as_str().into(),
                depth: row.depth as i32,
                direct_count: row.direct_count as i32,
                total_count: row.total_count as i32,
                has_children: row.has_children,
                expanded: row.expanded,
                selected: row.selected,
                move_blocked: row.move_blocked,
                virtual_row: row.virtual_row,
                kind: row.kind as i32,
            })
            .collect::<Vec<CategoryRowSlint>>(),
    ));
    ui.set_category_rows(category_rows);
    ui.set_shelf_sidebar_visible(snapshot.shelf.sidebar_visible);
    ui.set_shelf_selected_category(snapshot.shelf.selected_category_id.as_str().into());
    // 分类操作浮层（V1.1）。
    let dialog = &snapshot.dialog;
    ui.set_category_dialog_open(dialog.kind == DIALOG_KIND_CATEGORY);
    ui.set_category_dialog_mode(category_dialog_mode(dialog));
    ui.set_category_dialog_title(dialog.category_dialog_title.as_str().into());
    ui.set_category_dialog_parent(dialog.category_dialog_parent.as_str().into());
    ui.set_category_dialog_value(dialog.category_dialog_value.as_str().into());
    ui.set_category_dialog_error(dialog.category_dialog_error.as_str().into());
    ui.set_category_dialog_label(dialog.category_dialog_label.as_str().into());
    // 「可否确认」由 Rust 判定：新建/重命名需非空名；删除需已选去向；移动需已选目标。
    ui.set_category_dialog_can_confirm(category_dialog_can_confirm(dialog));
    // 单选高亮下标：**按形态取不同来源**（移动态与删除态的语义不同）。
    // 删除态：去向 1..3 → 单选项 0..2；移动态：用户所选的目标行下标（-1 = 未选）。
    ui.set_category_target_index(match category_dialog_mode(dialog) {
        2 => dialog.category_move_target_index,
        _ => dialog.category_delete_destination - 1,
    });
    // 分类行内菜单（V1.1）：下标由 Rust 依据已投影的行反查（界面不自己找）。
    ui.set_category_menu_id(snapshot.shelf.category_menu_id.as_str().into());
    ui.set_category_menu_offset(snapshot.shelf.category_menu_offset);
    // 移动态的目标行（分类专用属性，不与编码选择的 choice-rows 混用）。
    // 首项是**虚拟节点**（移到根下），由界面固定渲染；数据行里**不含**它 —— 否则
    // 它会占一个布局槽位（即使不可见），使首行下方多出一段间距（实测）。
    let target_rows: Vec<ChoiceRow> = dialog
        .category_menu_items
        .iter()
        .skip(1)
        .map(|row| ChoiceRow {
            name: row.name.as_str().into(),
            current: row.current,
            enabled: row.enabled,
        })
        .collect();
    ui.set_category_root_target(
        dialog
            .category_menu_items
            .first()
            .map(|row| row.name.as_str())
            .unwrap_or_default()
            .into(),
    );
    ui.set_category_target_rows(ModelRc::new(VecModel::from(target_rows)));

    // 阅读历史（V1.1）：流水行与组头（投影在 Rust，界面只渲染）。
    let history = &snapshot.history;
    let history_rows: Vec<HistoryRowSlint> = history
        .rows
        .iter()
        .map(|row| HistoryRowSlint {
            id: row.id.as_str().into(),
            book_id: row.book_id.as_str().into(),
            time_label: row.time_label.as_str().into(),
            book_title: row.book_title.as_str().into(),
            file_label: row.file_label.as_str().into(),
            position_label: row.position_label.as_str().into(),
            entry_kind_label: row.entry_kind_label.as_str().into(),
            entry_kind_tone: row.entry_kind_tone as i32,
        })
        .collect();
    ui.set_history_rows(ModelRc::new(VecModel::from(history_rows)));
    let history_groups: Vec<HistoryGroupHeadSlint> = history
        .groups
        .iter()
        .map(|group| HistoryGroupHeadSlint {
            book_id: group.book_id.as_str().into(),
            book_title: group.book_title.as_str().into(),
            count: group.count as i32,
            last_time_label: group.last_time_label.as_str().into(),
            expanded: group.expanded,
        })
        .collect();
    ui.set_history_groups(ModelRc::new(VecModel::from(history_groups)));
    ui.set_history_grouped(history.grouped);
    ui.set_history_empty(history.empty);
    ui.set_history_empty_title(history.empty_title.as_str().into());
    ui.set_history_empty_desc(history.empty_desc.as_str().into());
    ui.set_history_count(history.count_label.as_str().into());
    ui.set_history_mode(snapshot.history_mode);

    // 导入归类浮层（V1.1）。
    ui.set_organize_dialog_open(dialog.kind == DIALOG_KIND_ORGANIZE);
    ui.set_organize_title(dialog.organize_title.as_str().into());
    ui.set_organize_scope(dialog.organize_scope.as_str().into());
    ui.set_organize_summary(dialog.organize_summary.as_str().into());
    ui.set_organize_remember(dialog.organize_remember);
    let organize_preview: Vec<OrganizeRowSlint> = dialog
        .organize_preview
        .iter()
        .map(|row| OrganizeRowSlint {
            name: row.name.as_str().into(),
            count: row.count.as_str().into(),
        })
        .collect();
    ui.set_organize_preview(ModelRc::new(VecModel::from(organize_preview)));

    // ---- 设置 ----
    let settings_rows: Vec<SettingsRow> = snapshot
        .settings
        .rows
        .iter()
        .map(|row| SettingsRow {
            key: row.key.as_str().into(),
            label: row.label.as_str().into(),
            value: row.value.as_str().into(),
            note: row.note.as_str().into(),
            effective: row.effective,
            kind: row.kind,
            // V1.1：基色色块（Rust 已解析；界面直接用，不做颜色解析）。
            swatch: slint::Color::from_argb_u8(
                row.swatch.3,
                row.swatch.0,
                row.swatch.1,
                row.swatch.2,
            ),
            section: row.section,
            value_min: row.value_min,
            value_max: row.value_max,
            value_step: row.value_step,
            value_current: row.value_current,
            options: ModelRc::new(VecModel::from(
                row.options
                    .iter()
                    .map(|option| slint::SharedString::from(option.as_str()))
                    .collect::<Vec<_>>(),
            )),
            current_index: row.current_index,
            checked: row.checked,
            mono: row.mono,
            secret: row.secret,
            range_label: row.range_label.as_str().into(),
            row_height: row.row_height as f32,
            offset_y: row.offset_y as f32,
        })
        .collect();
    ui.set_settings_rows(ModelRc::new(VecModel::from(settings_rows)));
    ui.set_settings_note(snapshot.settings.note.as_str().into());
    ui.set_settings_content_height(snapshot.settings.content_height as f32);
    ui.set_settings_scroll_y(snapshot.settings.scroll_y as f32);
    ui.set_settings_viewport_height(snapshot.settings.viewport_height as f32);
    ui.set_settings_select_open(snapshot.settings.select_open);
    ui.set_settings_select_y(snapshot.settings.select_y as f32);
    ui.set_settings_select_key(snapshot.settings.select_key.as_str().into());
    ui.set_settings_select_index(snapshot.settings.select_index);
    ui.set_settings_select_options(ModelRc::new(VecModel::from(
        snapshot
            .settings
            .select_options
            .iter()
            .map(|option| option.as_str().into())
            .collect::<Vec<_>>(),
    )));
    ui.set_settings_data_path(snapshot.settings.data_path.as_str().into());

    // ---- 导入 / 错误 ----
    ui.set_import_file(snapshot.import.file.as_str().into());
    ui.set_import_size(snapshot.import.size.as_str().into());
    ui.set_import_percent(snapshot.import.percent);
    let steps: Vec<StepRow> = snapshot
        .import
        .steps
        .iter()
        .map(|step| StepRow {
            label: step.label.as_str().into(),
            state: step.state,
        })
        .collect();
    ui.set_import_steps(ModelRc::new(VecModel::from(steps)));
    ui.set_import_note(snapshot.import.note.as_str().into());
    ui.set_error_title(snapshot.error.title.as_str().into());
    ui.set_error_reason(snapshot.error.reason.as_str().into());
    ui.set_error_details(snapshot.error.details.as_str().into());

    if state_log_enabled() {
        let row_status = snapshot
            .shelf
            .rows
            .first()
            .map(|row| row.status.clone())
            .unwrap_or_default();
        let line = format!(
            "NR-STATE screen={} index={} rows={} menu_open={} theme_dark={} row_status={} \
             chapter={} chapters={} toc_rows={} toc_open={} toc_matches={} marks={} marks_open={} mark_sel={} \
             gesture={} progress={} settings={} encoding={} dialog={} dlg_target={} toast={} shelf_view={} shelf_sort={} \
             shelf_search={} settings_h={} status={}",
            snapshot.screen.slint_name(),
            snapshot.screen.index(),
            snapshot.shelf.rows.len(),
            u8::from(snapshot.reader.toolbar_open),
            u8::from(snapshot.theme_dark),
            row_status,
            snapshot.reader.chapter_sequence,
            snapshot.reader.chapter_total,
            snapshot.reader.toc_rows.len(),
            u8::from(snapshot.reader.toc_open),
            snapshot.reader.toc_match_total,
            snapshot.reader.mark_total,
            u8::from(snapshot.reader.marks_open),
            snapshot.reader.mark_selected,
            u8::from(snapshot.reader.gesture_mode),
            snapshot.reader.progress_status.replace(' ', "_"),
            snapshot.settings.rows.len(),
            snapshot.reader.encoding_name.replace(' ', "_"),
            snapshot.dialog.kind,
            // 浮层单选高亮下标（**界面实际收到的值**）：把「回显」也纳入程序化判据。
            // 动机：此前端到端只核对**数据库写入**，漏掉了「写入正确 ≠ 回显正确」
            // （实测缺陷：目标 id 写对了，但单选高亮恒在首项）。
            match crate::ui::category_dialog_mode(&snapshot.dialog) {
                2 => snapshot.dialog.category_move_target_index,
                _ => snapshot.dialog.category_delete_destination - 1,
            },
            u8::from(snapshot.toast.visible),
            snapshot.shelf.view,
            snapshot.shelf.sort_label.replace(' ', "_"),
            snapshot.shelf.search.replace(' ', "_"),
            snapshot.settings.content_height,
            snapshot.status_text
        );
        println!("{line}");
        let _ = std::io::stdout().flush();
    }
}

/// 取当前状态并投影一次（本地交互后调用）。
fn refresh(ui: &AppWindow, state: &Arc<Mutex<AppState>>) {
    let snapshot = lock(state).project();
    apply_snapshot(ui, &snapshot);
}

/// 以「改状态 + 重新投影」的方式处理一次本地交互。
fn mutate_and_refresh(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    mutate: impl FnOnce(&mut AppState),
) {
    {
        let mut guard = lock(state);
        mutate(&mut guard);
    }
    refresh(ui, state);
}

/// 提交一次书架刷新（导入 / 重新关联 / 行级动作后让列表与状态重新来自数据库）。
fn submit_shelf_refresh(state: &Arc<Mutex<AppState>>, channel: &JobChannel, db_path: &Path) {
    let request = lock(state).next_shelf_request(db_path.to_path_buf());
    let _ = channel.submit(request);
}

/// 同步导入后立即同步刷新书架（阶段 0；数据量小，直接在当前线程读库）。
fn refresh_shelf_now(ui: &AppWindow, state: &Arc<Mutex<AppState>>, db_path: &Path) {
    let request = lock(state).next_shelf_request(db_path.to_path_buf());
    let result = crate::shelf::shelf_job(request);
    let _ = lock(state).apply_result(result);
    refresh(ui, state);
}

/// 分类操作浮层的 `DialogView.kind`（名称态：新建/重命名共用）。
pub const DIALOG_KIND_CATEGORY: i32 = 5;

/// 导入归类浮层的 `DialogView.kind`（V1.1；规格 R6）。
pub const DIALOG_KIND_ORGANIZE: i32 = 6;

/// 分类浮层的子模式（0=新建/重命名 1=删除 2=移动）。
///
/// 口径：**Rust 依据 `DialogView` 的字段自行判断当前形态**，界面不携带额外语义；
/// 非分类浮层返回 -1（界面据此不渲染分类专属区块）。
pub fn category_dialog_mode(dialog: &app_state::DialogView) -> i32 {
    if dialog.kind != DIALOG_KIND_CATEGORY {
        return -1;
    }
    // 删除态：目标 id 非空 ⇒ 有目标分类，处在「删除去向」形态。
    if !dialog.category_delete_id.is_empty() {
        return 1;
    }
    // 移动态：父分类字段被显式置为「移动」标记（由打开移动浮层时写入）。
    if dialog.category_dialog_label == "移动" {
        return 2;
    }
    0
}

/// 分类浮层：「可否确认」判定（**Rust 侧**；界面不得自行推断）。
///
/// - 名称态（新建/重命名）：名称 trim 后非空才可确认；
/// - 删除态：**必须已选去向**（规格 R3 / 设计稿 C4「必选」），未选时按钮保持 disabled；
/// - 非分类浮层：false。
pub fn category_dialog_can_confirm(dialog: &app_state::DialogView) -> bool {
    if dialog.kind != DIALOG_KIND_CATEGORY {
        return false;
    }
    if !dialog.category_dialog_value.trim().is_empty() {
        return true;
    }
    // 名称为空时，只有「已选去向」才允许确认（即删除态）。
    dialog.category_delete_destination != 0
}

/// 打开导入归类浮层（V1.1；规格 R6 / 设计稿 C7）。
///
/// 只做**预览**（不写库）：扫描 → 统计将建的目录名分类 → 填浮层字段。
/// 真正的导入在用户点确认后才执行。
fn open_organize_dialog(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    picked: Vec<PathBuf>,
) {
    // 目录 → 扫描；多文件 → 直接用。
    let mut files: Vec<PathBuf> = Vec::new();
    for item in &picked {
        if item.is_dir() {
            match crate::batch_import::scan_txt_files(item) {
                Ok(mut found) => files.append(&mut found),
                Err(error) => {
                    let message = format!("扫描目录失败：{}", error.message());
                    mutate_and_refresh(ui, state, |guard| {
                        guard.close_dialog();
                        guard.set_status(message);
                    });
                    return;
                }
            }
        } else {
            files.push(item.clone());
        }
    }
    if files.is_empty() {
        mutate_and_refresh(ui, state, |guard| {
            guard.close_dialog();
            guard.set_status("所选范围内没有 TXT 文件；未做任何改动".to_string());
        });
        return;
    }

    // 预览：按「直接父目录名」统计（**只算不建**，与 `plan_import` 同一口径）。
    let mut counts: std::collections::BTreeMap<String, usize> = BTreeMap::new();
    let mut without_parent = 0usize;
    for file in &files {
        match crate::batch_import::parent_directory_name(file) {
            Some(name) => *counts.entry(name).or_default() += 1,
            None => without_parent += 1,
        }
    }
    let preview: Vec<OrganizeRowView> = counts
        .iter()
        .map(|(name, count)| OrganizeRowView {
            name: format!("分类「{name}」"),
            count: format!("{count} 本"),
        })
        .collect();
    let summary = if without_parent > 0 {
        format!(
            "共选中 {} 本 TXT；按目录名归类将新建 {} 个分类，另有 {without_parent} 本无上级目录名将直接归入当前分类。",
            files.len(),
            counts.len()
        )
    } else {
        format!(
            "共选中 {} 本 TXT；按目录名归类将新建 {} 个分类。",
            files.len(),
            counts.len()
        )
    };

    let scope_label = {
        let guard = lock(state);
        crate::category_tree::breadcrumb_scope_label(guard.shelf_category())
    };

    mutate_and_refresh(ui, state, |guard| {
        let mut dialog = guard.dialog().clone();
        dialog.kind = DIALOG_KIND_ORGANIZE;
        dialog.organize_title = "批量导入并归类".to_string();
        dialog.organize_scope = format!("导入到：{scope_label}");
        dialog.organize_summary = summary.clone();
        dialog.organize_preview = preview.clone();
        dialog.organize_remember = false;
        dialog.organize_paths = files.clone();
        guard.set_dialog(dialog);
    });
    let _ = db_path;
}

/// 执行导入归类（V1.1；`organized = true` 走「按目录名归类」）。
///
/// 与界面按钮**共用**本函数（驱动与点击同一条路径）。
fn execute_organize_import(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    channel: &JobChannel,
    db_path: &Path,
    organized: bool,
) {
    let dialog = lock(state).dialog().clone();
    let paths = dialog.organize_paths.clone();
    if paths.is_empty() {
        mutate_and_refresh(ui, state, |guard| {
            guard.close_dialog();
            guard.set_status("没有待导入的文件；未做任何改动".to_string());
        });
        return;
    }
    let current_category = {
        let guard = lock(state);
        guard.shelf_selected_id()
    };
    let choice = crate::batch_import::OrganizeChoice {
        organize: if organized {
            crate::batch_import::OrganizeByDirectory::Yes
        } else {
            crate::batch_import::OrganizeByDirectory::No
        },
        remember: dialog.organize_remember,
    };
    // 直接用浮层期间**已扫描好的文件列表**执行（不重扫目录 ——
    // 否则用户勾选后文件变动会让预览与实际不一致）。
    let now = import::now_unix();
    let outcome = (|| -> Result<crate::batch_import::BatchImportReport, String> {
        let (planned, created) =
            crate::batch_import::plan_import(db_path, &paths, choice, current_category, now)
                .map_err(|error| error.message().to_string())?;
        let mut report = crate::batch_import::run_import(db_path, &planned, now);
        report.created_categories = created;
        Ok(report)
    })();
    let text = match outcome {
        Ok(report) => report.message(),
        Err(message) => format!("批量导入未完成：{message}"),
    };
    // 「记住我的选择」：勾选才持久化；未勾选**清除**已有记录（用户可反悔）。
    if let Err(error) = crate::settings::save_import_organize_choice(
        db_path,
        dialog.organize_remember.then_some(organized),
        now,
    ) {
        let message = error.message();
        mutate_and_refresh(ui, state, |guard| {
            guard.close_dialog();
            guard.set_status(format!("批量导入已完成，但未能保存「记住」选择：{message}"));
        });
        submit_shelf_refresh(state, channel, db_path);
        return;
    }
    mutate_and_refresh(ui, state, |guard| {
        guard.close_dialog();
        guard.set_status(text);
    });
    submit_shelf_refresh(state, channel, db_path);
}

/// 分类驱动动作（`NR_CATEGORY_*` 的解析结果；V1.1）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CategoryDrive {
    /// 新建（`parent = None` = 根下）。
    Create { parent: Option<i64>, name: String },
    /// 重命名。
    Rename { id: i64, name: String },
    /// 移动（`target = None` = 移到根下）。
    Move { id: i64, target: Option<i64> },
    /// 删除（`choice` 为 `None` 时**必须被拒**，规格 R3）。
    Delete {
        id: i64,
        choice: crate::category_ops::DeleteChoice,
    },
}

/// 执行一个分类驱动动作并刷新书架。
///
/// 口径：**与界面浮层调用同一组 `category_ops` 函数**（不复制判定逻辑），
/// 结果一律写进状态栏（成功或失败都可核对）。
fn drive_category(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    channel: &JobChannel,
    db_path: &Path,
    drive: CategoryDrive,
) {
    let outcome: Result<String, String> = match drive {
        CategoryDrive::Create { parent, name } => {
            crate::category_ops::create_category(db_path, parent, name.trim())
        }
        CategoryDrive::Rename { id, name } => {
            crate::category_ops::rename_category(db_path, id, name.trim())
        }
        CategoryDrive::Move { id, target } => {
            crate::category_ops::move_category(db_path, id, target)
        }
        CategoryDrive::Delete { id, choice } => {
            crate::category_ops::delete_category(db_path, id, choice)
        }
    };
    let text = match outcome {
        Ok(message) => message,
        Err(message) => format!("分类操作未完成：{message}"),
    };
    mutate_and_refresh(ui, state, |guard| {
        guard.set_status(text);
    });
    submit_shelf_refresh(state, channel, db_path);
}

/// 阅读目标的启动选择（`None` = 不自动打开书籍；`first` = 书架第一本）。
fn reader_selection_from_env() -> Option<String> {
    let value = std::env::var(READER_BOOK_ENV).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// 读取整数环境变量（非法/未设置返回 `None`）。
fn env_i64(name: &str) -> Option<i64> {
    std::env::var(name).ok()?.trim().parse::<i64>().ok()
}

/// 读取文本环境变量（未设置/空串返回 `None`）。
fn env_text(name: &str) -> Option<String> {
    let value = std::env::var(name).ok()?;
    if value.trim().is_empty() {
        None
    } else {
        Some(value.trim().to_string())
    }
}

/// 读取浮点环境变量（非法/未设置返回 `None`）。
fn env_f64(name: &str) -> Option<f64> {
    std::env::var(name).ok()?.trim().parse::<f64>().ok()
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// 投影「测量与渲染共用」的排版参数（字号 / 行盒 / 字体族）。
fn apply_reader_typography(
    ui: &AppWindow,
    font_size_px: u32,
    line_pitch_px: u32,
    font_family: &str,
) {
    ui.set_reader_body_font_size(font_size_px as f32);
    ui.set_reader_line_pitch(line_pitch_px as f32);
    ui.set_reader_body_font_family(font_family.into());
}

/// 当前页对应的内容位置（进度保存与书签新增共用；锚点由核心采样）。
fn captured_position(session: &ReadingSession) -> Option<SavedPosition> {
    let page = session.runtime.page()?;
    let chapter_index = session.toc.sequence_at_offset(page.start_byte);
    let book = session.runtime.book();
    progress::capture(&book.path, book.book_id, chapter_index, page.start_byte).ok()
}

/// 把一次分页结果投影到应用状态：正文只来自有限窗口的测量结果（绝不放整本）。
fn project_reader_outcome(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    session: &ReadingSession,
    outcome: &PageOutcome,
    prefix: &str,
) {
    match outcome {
        PageOutcome::Ready(page) => {
            let title = session.runtime.book().title.clone();
            let text = page.text();
            let label = page.label();
            let status = format!(
                "{prefix}：{label} · 字节 {}..{} · 排版世代 {}",
                page.start_byte,
                page.end_byte,
                session.runtime.layout_id()
            );
            let chapter_label = session.chapter_label();
            let heading = session.heading();
            let chapter_title = session.toc.title_at(session.current_chapter());
            let permille = session.runtime.progress_permille();
            let (cx, cy, cw, ch) = session.column_geometry();
            mutate_and_refresh(ui, state, |guard| {
                guard.set_reader_page(title, chapter_title, text, label);
                guard.set_reader_heading(heading);
                guard.set_chapter(
                    session.current_chapter(),
                    session.toc.len(),
                    session.toc.title_at(session.current_chapter()),
                );
                guard.set_chapter_label(chapter_label);
                guard.set_reader_column(cx, cy, cw, ch);
                guard.set_progress_permille(permille);
                guard.set_status(status);
                guard.set_progress_percent(crate::pagination::format_progress_percent(permille));
            });
        }
        other => {
            let status = format!("{prefix}：{}", other.describe());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_status(status);
            });
        }
    }
    let typography = session.runtime.typography();
    apply_reader_typography(
        ui,
        typography.font_size_px(),
        typography.line_pitch_px(),
        &typography.font_family.clone(),
    );
    log_line(&session.runtime.state_log());
}

/// 投影章节目录窗口（有界；按搜索关键词过滤）与当前章节。
fn project_toc(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    session: &ReadingSession,
    window_first: Option<u32>,
) {
    let current = session.current_chapter();
    let total = session.toc.len();
    let search = lock(state).toc_search().to_string();
    // 过滤（有界窗口在过滤后的列表上计算；序号仍是真实章节序号）。
    let matched: Vec<u32> = (0..total as u32)
        .filter(|sequence| {
            let title = session.toc.title_at(*sequence);
            search.trim().is_empty() || title.to_lowercase().contains(&search.trim().to_lowercase())
        })
        .collect();
    let match_total = matched.len();
    let span = TOC_WINDOW.min(match_total);
    let default_first = matched
        .iter()
        .position(|sequence| *sequence == current)
        .map(|index| index.saturating_sub(span / 3) as u32)
        .unwrap_or(0);
    let first = match window_first {
        Some(first) => first,
        None => default_first,
    };
    let max_first = match_total.saturating_sub(span);
    let first = (first as usize).min(max_first);
    let rows: Vec<TocRowData> = matched[first..first + span]
        .iter()
        .filter_map(|sequence| {
            session.toc.entry(*sequence).map(|entry| TocRowData {
                sequence: sequence.to_string(),
                title: entry.title,
                meta: format!("偏移 {}", entry.start_byte),
                current: *sequence == current,
            })
        })
        .collect();
    let readout = if match_total == 0 {
        "0 / 0".to_string()
    } else {
        format!(
            "{} / {}",
            (first + rows.len().min(1)).min(match_total),
            match_total
        )
    };
    let count_label = if search.trim().is_empty() {
        format!("{total} 章")
    } else {
        format!("匹配 {match_total} / {total} 章")
    };
    let label = session.chapter_label();
    let title = session.toc.title_at(current);
    let book_id = session.runtime.book().book_id;
    mutate_and_refresh(ui, state, |guard| {
        guard.set_toc_rows(
            rows.clone(),
            first as u32,
            current,
            total,
            match_total,
            readout.clone(),
            count_label.clone(),
        );
        guard.set_chapter(current, total, title);
        guard.set_chapter_label(label);
    });
    log_line(&session.toc.state_log(book_id, current, first as u32));
}

/// 投影书签窗口（有界；按标题过滤；含选中与删除待确认态）。
fn project_marks(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &ReadingSession,
    offset: Option<u32>,
) {
    let book_id = session.runtime.book().book_id;
    let targets = bookmarks::list(db_path, book_id).unwrap_or_default();
    let current = session.current_chapter();
    let (search, selected, pending, first_hint) = {
        let guard = lock(state);
        (
            guard.mark_search().to_string(),
            guard.mark_selected().to_string(),
            guard.reader().mark_delete_pending.clone(),
            guard.reader().mark_window_first as usize,
        )
    };
    let first = offset.map(|value| value as usize).unwrap_or(first_hint);
    let (first, rows) = bookmarks::window(
        &targets,
        Some(&session.toc),
        current,
        &search,
        first,
        bookmarks::MARKS_PER_PAGE,
        &selected,
        &pending,
    );
    let match_total = if search.trim().is_empty() {
        targets.len()
    } else {
        targets
            .iter()
            .filter(|target| {
                target
                    .title
                    .to_lowercase()
                    .contains(&search.trim().to_lowercase())
            })
            .count()
    };
    let readout = if match_total == 0 {
        "0 / 0".to_string()
    } else {
        format!(
            "{} / {}",
            (first + rows.len().min(1)).min(match_total),
            match_total
        )
    };
    let count_label = if search.trim().is_empty() {
        format!("{} 条", targets.len())
    } else {
        format!("匹配 {match_total} / {} 条", targets.len())
    };
    mutate_and_refresh(ui, state, |guard| {
        guard.set_mark_rows(
            rows.clone(),
            first as u32,
            targets.len(),
            readout.clone(),
            count_label.clone(),
        );
    });
}

/// 保存当前位置（用户入口：翻页 / 章节跳转 / 书签跳转 / 「保存进度」/ 退出前的脏位置）。
fn save_current(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    prefix: &str,
) {
    let Some(position) = captured_position(session) else {
        log_line("NR-PROGRESS op=save skipped=1 reason=no_page");
        return;
    };
    let loaded = {
        let mut guard = lock(tracker);
        if !guard.mark(position.clone()) {
            false
        } else {
            guard.take().is_some()
        }
    };
    if !loaded {
        let text = format!(
            "{prefix}：位置未变化，未写库（第 {} 章 · 偏移 {} 字节）",
            position.chapter_index + 1,
            position.byte_offset
        );
        mutate_and_refresh(ui, state, |guard| {
            guard.set_progress_and_status(text.clone(), text);
        });
        log_line(&format!(
            "NR-PROGRESS op=save skipped=1 idempotent=1 chapter={} offset={}",
            position.chapter_index, position.byte_offset
        ));
        return;
    }
    match progress::save(db_path, &position, import::now_unix()) {
        Ok(report) => {
            let line = report.as_log(&position);
            lock(tracker).note_saved(position.clone(), report);
            let progress = format!("已保存进度：{}", position.describe());
            let status = format!("{prefix}：进度已保存（{}）", position.describe());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(progress, status);
            });
            log_line(&line);
        }
        Err(error) => {
            let text = format!("{prefix}：{}", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!(
                "NR-PROGRESS op=save error=1 detail={}",
                error.message()
            ));
        }
    }
}

/// 以**用户入口**翻页（n 页；正数向后、负数向前），并在位置变化后保存进度。
fn user_turns(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &mut ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    turns: i32,
    prefix: &str,
) -> PageOutcome {
    let mut outcome = session
        .runtime
        .page()
        .map(PageOutcome::Ready)
        .unwrap_or_else(|| session.jump_to(0));
    for _ in 0..turns.abs() {
        outcome = if turns >= 0 {
            session.runtime.next_page()
        } else {
            session.runtime.prev_page()
        };
        if !outcome.is_ready() {
            break;
        }
    }
    project_reader_outcome(ui, state, session, &outcome, prefix);
    project_toc(ui, state, session, None);
    if turns != 0 {
        save_current(ui, state, db_path, session, tracker, prefix);
    }
    outcome
}

/// 翻页入口（键盘 / 滚轮共用）：与「上一页 / 下一页」按钮**同一批函数**（`user_turns`）。
fn turn_pages(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    reader: &Arc<Mutex<Option<ReadingSession>>>,
    tracker: &Arc<Mutex<ProgressTracker>>,
    turn: PageTurn,
    prefix: &str,
) {
    let mut guard = lock(reader);
    match guard.as_mut() {
        Some(session) => {
            let _ = user_turns(ui, state, db_path, session, tracker, turn.delta(), prefix);
        }
        None => mutate_and_refresh(ui, state, |guard| {
            guard.set_status(format!(
                "{prefix}：尚未打开书籍（请先在书架导入并打开 TXT）"
            ));
        }),
    }
}

/// 键盘输入（Slint `FocusScope.key-pressed` 的落点）→ 翻页意图 → 用户翻页入口。
fn dispatch_key_input(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    reader: &Arc<Mutex<Option<ReadingSession>>>,
    tracker: &Arc<Mutex<ProgressTracker>>,
    key_text: &str,
    text_input_focused: bool,
) {
    let focused = u8::from(text_input_focused);
    match (
        input::key_name(key_text),
        input::key_intent(key_text, text_input_focused),
    ) {
        (Some(name), Some(turn)) => {
            log_line(&format!(
                "NR-INPUT kind=key key={name} intent={} focused={focused}",
                turn.log_name()
            ));
            turn_pages(
                ui,
                state,
                db_path,
                reader,
                tracker,
                turn,
                &format!("键盘翻页（{name}）"),
            );
        }
        (Some(name), None) => {
            log_line(&format!(
                "NR-INPUT kind=key key={name} intent=none focused={focused} blocked=text-input"
            ));
        }
        (None, _) => {}
    }
}

/// 鼠标滚轮输入（正文区 `TouchArea.scroll-event` 的落点）→ 翻页意图 → 用户翻页入口。
fn dispatch_wheel_input(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    reader: &Arc<Mutex<Option<ReadingSession>>>,
    tracker: &Arc<Mutex<ProgressTracker>>,
    delta_x: f32,
    delta_y: f32,
) {
    match input::wheel_intent(delta_x, delta_y) {
        Some(turn) => {
            log_line(&format!(
                "NR-INPUT kind=wheel delta_x={:.0} delta_y={:.0} intent={}",
                delta_x,
                delta_y,
                turn.log_name()
            ));
            turn_pages(
                ui,
                state,
                db_path,
                reader,
                tracker,
                turn,
                &format!("滚轮翻页（delta-y={:.0}）", delta_y),
            );
        }
        None => log_line(&format!(
            "NR-INPUT kind=wheel delta_x={:.0} delta_y={:.0} intent=none",
            delta_x, delta_y
        )),
    }
}

/// 滚轮事件的投递坐标：窗口中心（逻辑坐标）。
fn scroll_target(ui: &AppWindow) -> (f32, f32) {
    let size = ui.window().size();
    let scale = {
        let factor = ui.window().scale_factor();
        if factor > 0.0 {
            factor
        } else {
            1.0
        }
    };
    (
        size.width as f32 / scale / 2.0,
        size.height as f32 / scale / 2.0,
    )
}

/// 程序化输入注入（DT8 证据）：把环境变量给定的事件**投递给 Slint 窗口**。
fn dispatch_input_events(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    reader: &Arc<Mutex<Option<ReadingSession>>>,
    tracker: &Arc<Mutex<ProgressTracker>>,
    key_events: Option<&str>,
    wheel_events: Option<&str>,
) -> usize {
    let mut count = 0usize;
    let text_focused = env_flag(TEXT_FOCUS_ENV);
    if let Some(spec) = key_events {
        for name in spec
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            if text_focused {
                let Some(text) = input::key_text(name) else {
                    continue;
                };
                dispatch_key_input(ui, state, db_path, reader, tracker, text.as_str(), true);
                count += 1;
            } else if let Some(event) = input::key_event(name) {
                ui.window().dispatch_event(event);
                count += 1;
            }
        }
    }
    if let Some(spec) = wheel_events {
        for item in spec
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            let Ok(delta_y) = item.parse::<f32>() else {
                continue;
            };
            let (x, y) = scroll_target(ui);
            ui.window()
                .dispatch_event(input::scroll_event(x, y, 0.0, delta_y));
            count += 1;
        }
    }
    count
}

/// 跳转到字节偏移（章节跳转 / 书签跳转 / 进度恢复 / 进度条跳转共用），并保存新位置。
fn jump_to_offset(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &mut ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    byte_offset: u64,
    prefix: &str,
) -> PageOutcome {
    let outcome = session.jump_to(byte_offset);
    project_reader_outcome(ui, state, session, &outcome, prefix);
    project_toc(ui, state, session, None);
    save_current(ui, state, db_path, session, tracker, prefix);
    outcome
}

/// 章节跳转（目标 = 章节起始字节，来自核心章节索引）。
fn jump_to_chapter(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &mut ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    sequence: u32,
) -> Result<u64, chapters::ChapterError> {
    let target = chapters::jump_target(&session.toc, sequence)?;
    let prefix = format!("章节跳转（第 {} 章）", sequence + 1);
    let outcome = jump_to_offset(ui, state, db_path, session, tracker, target, &prefix);
    if outcome.is_ready() {
        mutate_and_refresh(ui, state, |guard| {
            guard.set_toc_open(false);
        });
    }
    log_line(&format!(
        "NR-CHAPTER op=jump sequence={} chapters={} target={} toc_closed={}",
        sequence,
        session.toc.len(),
        target,
        u8::from(outcome.is_ready())
    ));
    Ok(target)
}

/// 进度条点击 / 拖拽跳转（`ratio` ∈ [0,1]；与目录跳转共用同一位置校验路径）。
fn seek_progress(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &mut ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    ratio: f64,
) {
    let total = session.runtime.total_bytes();
    if total == 0 {
        mutate_and_refresh(ui, state, |guard| {
            guard.set_status("进度跳转：内容长度未知，本次请求已忽略");
        });
        return;
    }
    let ratio = ratio.clamp(0.0, 1.0);
    let target = ((total as f64) * ratio).round() as u64;
    let target = target.min(total.saturating_sub(1));
    let prefix = format!("进度跳转（{:.0}%）", ratio * 100.0);
    let outcome = jump_to_offset(ui, state, db_path, session, tracker, target, &prefix);
    let landing = session.runtime.progress_permille();
    let status = format!(
        "进度跳转：已到 {}（{}）；校验结果 {}",
        crate::pagination::format_progress_percent(landing),
        session.chapter_label(),
        outcome.describe()
    );
    mutate_and_refresh(ui, state, |guard| {
        guard.set_status(status.clone());
    });
    log_line(&format!(
        "NR-SEEK ratio={:.3} target={} start={} end={} permille={} ready={}",
        ratio,
        target,
        session
            .runtime
            .page()
            .map(|page| page.start_byte)
            .unwrap_or(0),
        session
            .runtime
            .page()
            .map(|page| page.end_byte)
            .unwrap_or(0),
        landing,
        u8::from(outcome.is_ready())
    ));
}

/// 编码选择行（7 种编码；当前生效项由 Rust 标记）。
fn encoding_rows_for(current: reading_source::TextEncoding) -> Vec<ChoiceRowData> {
    reading_source::TextEncoding::ALL
        .iter()
        .map(|encoding| ChoiceRowData {
            name: encoding.to_string(),
            current: *encoding == current,
            // 编码选择行永远可选（`enabled` 是 V1.1 为「移动分类」引入的字段）。
            enabled: true,
        })
        .collect()
}

/// 投影内容编码：展示名（用户指定时带「（手动）」）与选项弹窗行。
fn project_encoding(ui: &AppWindow, state: &Arc<Mutex<AppState>>, session: &ReadingSession) {
    let book = session.runtime.book();
    let manual = book.encoding_user_override;
    let label = if manual {
        format!("编码 {}（手动）", book.encoding)
    } else {
        format!("编码 {}", book.encoding)
    };
    let rows = encoding_rows_for(session.runtime.encoding());
    let current_index = rows
        .iter()
        .position(|row| row.current)
        .map(|index| index as i32)
        .unwrap_or(0);
    mutate_and_refresh(ui, state, |guard| {
        guard.set_encoding_label(label.clone(), manual);
        guard.set_encoding_rows(rows.clone());
    });
    let _ = current_index;
}

/// 打开选项弹窗（S8：编码等；界面只渲染，语义由 Rust 投影）。
fn open_options_dialog(ui: &AppWindow, state: &Arc<Mutex<AppState>>, session: &ReadingSession) {
    let book = session.runtime.book();
    let rows = encoding_rows_for(session.runtime.encoding());
    let current_index = rows
        .iter()
        .position(|row| row.current)
        .map(|index| index as i32)
        .unwrap_or(0);
    let meta = if book.encoding_user_override {
        format!("当前：{}（手动指定）", book.encoding)
    } else {
        format!("当前：{}（自动识别）", book.encoding)
    };
    mutate_and_refresh(ui, state, |guard| {
        guard.open_choices("选项：内容编码", meta.clone(), rows.clone(), current_index);
    });
}

/// 进入 / 退出沉浸阅读（界面按钮与程序化验证共用同一函数）。
fn apply_immersive(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &mut ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    immersive: bool,
) {
    match session.runtime.set_immersive(immersive) {
        Ok(result) => {
            mutate_and_refresh(ui, state, |guard| {
                guard.set_immersive(immersive);
            });
            project_reader_outcome(
                ui,
                state,
                session,
                &result.outcome,
                if immersive {
                    "沉浸阅读"
                } else {
                    "退出沉浸"
                },
            );
            project_toc(ui, state, session, None);
            save_current(ui, state, db_path, session, tracker, "沉浸阅读");
            log_line(&format!(
                "NR-IMMERSIVE immersive={} layout={} start={} lines={}",
                u8::from(immersive),
                session.runtime.layout_id(),
                session
                    .runtime
                    .page()
                    .map(|page| page.start_byte)
                    .unwrap_or(0),
                session
                    .runtime
                    .page()
                    .map(|page| page.line_count())
                    .unwrap_or(0),
            ));
        }
        Err(error) => set_status_text(ui, state, "沉浸阅读", &error.message()),
    }
}

/// 用户手动选择内容编码（选项弹窗「应用」入口）。顺序（每一步都是真实链路）：
/// 落库 + 递增内容索引版本 → 按新编码重建目录 → 按**字节位置**重建分页会话 → 投影与保存进度。
fn apply_encoding_override(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &mut ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    encoding: reading_source::TextEncoding,
) {
    let book_id = session.runtime.book().book_id;
    let now = import::now_unix();
    let report = match crate::encoding::override_encoding(db_path, book_id, encoding, now) {
        Ok(report) => report,
        Err(message) => {
            let text = format!("编码覆盖失败：{message}");
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!("NR-ENCODING override=1 error=1 detail={message}"));
            return;
        }
    };

    let mut book = session.runtime.book().clone();
    book.encoding = encoding;
    book.encoding_user_override = true;
    match chapters::ensure_toc(db_path, &book, now) {
        Ok(toc_report) => session.toc = toc_report.toc,
        Err(error) => {
            let text = format!("编码覆盖：目录重建失败（{}）", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!(
                "NR-ENCODING override=1 error=1 toc=0 detail={}",
                error.message()
            ));
            return;
        }
    }

    let reopen = match session.runtime.reopen_with_encoding(encoding) {
        Ok(result) => result,
        Err(error) => {
            let text = format!("编码覆盖：分页重建失败（{}）", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!(
                "NR-ENCODING override=1 error=1 reflow=0 detail={}",
                error.message()
            ));
            return;
        }
    };
    let retention = if reopen.offset_retained {
        format!("位置保持（偏移 {}）", reopen.requested_offset)
    } else {
        format!(
            "偏移 {} 在新编码下不是合法边界，已回到内容开头",
            reopen.requested_offset
        )
    };
    let status = format!(
        "编码已切换为 {}（索引版本 {}，{}）：{} 章",
        report.encoding,
        report.index_version,
        retention,
        session.toc.len(),
    );
    log_line(&session.runtime.reopen_state_log(&reopen));
    project_reader_outcome(ui, state, session, &reopen.outcome, "编码切换");
    project_toc(ui, state, session, None);
    project_encoding(ui, state, session);
    mutate_and_refresh(ui, state, |guard| {
        guard.close_dialog();
        guard.set_progress_and_status(status.clone(), status.clone());
    });
    save_current(ui, state, db_path, session, tracker, "编码切换");
}

/// 新增书签（位置 = 当前页的 `ContentPosition`）。
fn add_mark_at_current(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &ReadingSession,
    title: Option<&str>,
) -> Option<i64> {
    let Some(position) = captured_position(session) else {
        log_line("NR-MARK op=add skipped=1 reason=no_page");
        return None;
    };
    let title = match title {
        Some(title) if !title.trim().is_empty() => title.trim().to_string(),
        _ => bookmarks::default_title(&session.toc, position.chapter_index, position.byte_offset),
    };
    match bookmarks::add(db_path, &position, &title, import::now_unix()) {
        Ok(id) => {
            project_marks(ui, state, db_path, session, None);
            let count = bookmarks::list(db_path, session.runtime.book().book_id)
                .map(|marks| marks.len())
                .unwrap_or(0);
            let text = format!("已新增书签：{title}");
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
                guard.set_mark_selected(id.to_string());
                guard.set_mark_rename_text(String::new());
            });
            log_line(&bookmarks::state_log("add", id, count, None, &title));
            Some(id)
        }
        Err(error) => {
            let text = format!("新增书签失败：{}", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!(
                "NR-MARK op=add error=1 detail={}",
                error.message()
            ));
            None
        }
    }
}

/// 跳转到书签（目标 = 书签的内容位置）。
fn jump_to_mark(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &mut ReadingSession,
    tracker: &Arc<Mutex<ProgressTracker>>,
    id: i64,
) {
    match bookmarks::target(db_path, id) {
        Ok(target) => {
            let prefix = format!("书签跳转（{id}）");
            jump_to_offset(
                ui,
                state,
                db_path,
                session,
                tracker,
                target.byte_offset,
                &prefix,
            );
            let count = bookmarks::list(db_path, session.runtime.book().book_id)
                .map(|marks| marks.len())
                .unwrap_or(0);
            log_line(&target.as_log(count));
        }
        Err(error) => {
            let text = format!("书签跳转失败：{}", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!(
                "NR-MARK op=jump error=1 detail={}",
                error.message()
            ));
        }
    }
}

/// 重命名书签（界面入口：仅用当前选中的书签 + 输入框文本）。
fn rename_selected_mark(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &ReadingSession,
    id: i64,
    title: &str,
) {
    match bookmarks::rename(db_path, id, title, import::now_unix()) {
        Ok(true) => {
            project_marks(ui, state, db_path, session, None);
            let text = format!("书签已重命名：{title}");
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
                guard.set_mark_rename_text(String::new());
            });
            log_line(&bookmarks::state_log("rename", id, 0, None, title));
        }
        Ok(false) => {
            let text = "重命名失败：书签不存在".to_string();
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!("NR-MARK op=rename error=1 id={id}"));
        }
        Err(error) => {
            let text = format!("重命名失败：{}", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!(
                "NR-MARK op=rename error=1 id={id} detail={}",
                error.message()
            ));
        }
    }
}

/// 删除书签（行内两段确认后的真正删除）。
fn delete_mark(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    session: &ReadingSession,
    id: i64,
) {
    match bookmarks::remove(db_path, id) {
        Ok(true) => {
            project_marks(ui, state, db_path, session, None);
            let text = format!("已删除书签 {id}");
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
                guard.set_mark_selected(String::new());
                guard.set_mark_delete_pending(String::new());
            });
            log_line(&bookmarks::state_log("delete", id, 0, None, ""));
        }
        Ok(false) => {
            let text = format!("删除失败：书签 {id} 不存在");
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!("NR-MARK op=delete error=1 id={id}"));
        }
        Err(error) => {
            let text = format!("删除失败：{}", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_progress_and_status(text.clone(), text);
            });
            log_line(&format!(
                "NR-MARK op=delete error=1 id={id} detail={}",
                error.message()
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// Toast
// ---------------------------------------------------------------------------

/// Toast 令牌序列（旧定时器按令牌失效，不会清除新提示）。
static TOAST_SEQ: AtomicU64 = AtomicU64::new(1);

/// 显示 Toast，并在 [`TOAST_MS`] 后由一次性定时器清除（不产生持续出帧）。
fn show_toast(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    text: impl Into<String>,
    action_label: impl Into<String>,
    action: impl Into<String>,
) {
    let token = TOAST_SEQ.fetch_add(1, Ordering::SeqCst);
    mutate_and_refresh(ui, state, |guard| {
        guard.show_toast(text, action_label, action, token);
    });
    let weak = ui.as_weak();
    let state = Arc::clone(state);
    slint::Timer::single_shot(Duration::from_millis(TOAST_MS), move || {
        let cleared = {
            let mut guard = lock(&state);
            guard.clear_toast(token)
        };
        if cleared {
            if let Some(ui) = weak.upgrade() {
                refresh(&ui, &state);
            }
        }
    });
}

// ---------------------------------------------------------------------------
// 设置
// ---------------------------------------------------------------------------

/// 应用一次设置变更并重新投影（含重排与主题重注入）。
fn apply_settings_value(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    settings: &Arc<Mutex<GlobalSettings>>,
    session: Option<&mut ReadingSession>,
    key: &str,
    change: SettingsChange,
) -> Option<String> {
    let (changed, log, error) = {
        let mut guard = lock(settings);
        match change {
            SettingsChange::Delta(delta) => match guard.adjust(key, delta as i64) {
                Ok(true) => (true, guard.state_log(1), None),
                Ok(false) => (false, guard.state_log(0), None),
                Err(error) => (false, String::new(), Some(error.message())),
            },
            SettingsChange::ControlInt(value) => match guard.set_control_value(key, value) {
                Ok(changed) => (changed, guard.state_log(usize::from(changed)), None),
                Err(error) => (false, String::new(), Some(error.message())),
            },
            SettingsChange::Text(ref text) => match guard.set_text(key, text) {
                Ok(()) => (true, guard.state_log(1), None),
                Err(error) => (false, String::new(), Some(error.message())),
            },
            SettingsChange::OptionIndex(index) => match guard.set_option_index(key, index) {
                Ok(()) => (true, guard.state_log(1), None),
                Err(error) => (false, String::new(), Some(error.message())),
            },
            SettingsChange::Pairs(ref pairs) => {
                let mut changed = 0usize;
                let mut last_error = None;
                for (pair_key, pair_value) in pairs {
                    match guard.set_text(pair_key, pair_value) {
                        Ok(()) => changed += 1,
                        Err(error) => last_error = Some(error.message()),
                    }
                }
                (changed > 0, guard.state_log(changed), last_error)
            }
        }
    };
    if let Some(error) = error {
        let text = format!("设置失败：{error}");
        mutate_and_refresh(ui, state, |guard| {
            guard.set_progress_and_status(text.clone(), text);
        });
        log_line(&format!("NR-SETTINGS error=1 detail={error}"));
        return None;
    }
    if !changed {
        let text = format!("设置未变化：{key}");
        mutate_and_refresh(ui, state, |guard| {
            guard.set_progress_and_status(text.clone(), text);
        });
        log_line(&log);
        return None;
    }
    if let Err(error) = settings::save(db_path, &lock(settings), import::now_unix()) {
        let text = format!("设置落库失败：{}", error.message());
        mutate_and_refresh(ui, state, |guard| {
            guard.set_progress_and_status(text.clone(), text);
        });
        log_line(&format!("NR-SETTINGS error=1 detail={}", error.message()));
        return None;
    }
    let typography = lock(settings).typography();
    let gesture = lock(settings).gesture_mode();
    let dark = lock(settings).theme_dark();
    let margins = reader_margins(&lock(settings));
    let view = settings::view_for(db_path, &lock(settings));
    // 边距变了 → **两处**必须同步，否则「界面留白已变、排版没变」：
    //   ①投影层 `UiMetrics`（决定 Slint 渲染的正文区位置）；
    //   ②阅读侧的 `LayoutMetrics` 副本（决定分页的行宽 / 每页行数）。
    let margins_touched = key == settings::KEY_MARGIN_X || key == settings::KEY_MARGIN_Y;
    let runtime_metrics = LayoutMetrics::DESKTOP.with_reader_margins(margins.x, margins.y);
    if margins_touched {
        apply_layout_metrics_with_margins(ui, &LayoutMetrics::DESKTOP, margins);
    }
    if let Some(session) = session {
        if margins_touched {
            if let Ok(result) = session.runtime.set_layout_metrics(runtime_metrics) {
                project_reader_outcome(ui, state, session, &result.outcome, "边距");
            }
        } else if let Ok(result) = session.runtime.set_typography_settings(typography) {
            project_reader_outcome(ui, state, session, &result.outcome, "设置");
        }
    }
    // 主题类设置变更后**重算派生配色**（明暗切换时派生方向不同）。
    if let Err(message) = apply_custom_theme(ui, &db_path, dark) {
        log_line(&format!("NR-THEME applied=0 detail={message}"));
        apply_palette(ui, dark);
    }
    mutate_and_refresh(ui, state, |guard| {
        guard.set_settings_view(view.clone());
        guard.set_gesture_mode(gesture);
        guard.set_status(format!("设置已保存：{key}"));
    });
    log_line(&log);
    Some(log)
}

/// 一次设置变更的口径。
enum SettingsChange {
    /// 控件口径步长（循环字段 / 快捷键式调整）。
    Delta(i32),
    /// 控件口径绝对值（滑杆 / 开关）。
    ControlInt(i32),
    /// 显示口径文本（数值框输入；由 Rust 解析）。
    Text(String),
    /// 枚举下标（单选组）。
    OptionIndex(i32),
    /// `key=value` 组合（程序化驱动）。
    Pairs(Vec<(String, String)>),
}

/// 解析 `key=value,key=value` 形式的设置驱动串。
fn parse_setting_pairs(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut pairs = Vec::new();
    for chunk in text.split(',') {
        let chunk = chunk.trim();
        if chunk.is_empty() {
            continue;
        }
        let (key, value) = chunk
            .split_once('=')
            .ok_or_else(|| format!("设置项 `{chunk}` 缺少 `=`"))?;
        pairs.push((key.trim().to_string(), value.trim().to_string()));
    }
    if pairs.is_empty() {
        return Err("设置驱动串为空".to_string());
    }
    Ok(pairs)
}

/// 从全局设置读出正文留白覆盖（`None` = 未设置 → 跟随版式常量）。
///
/// **默认口径（2026-10-03 方案 A）**：核心 `ReaderSettings::default()` 的边距已对齐
/// 桌面基线档（48px / 32px）。但**默认值视为「未覆盖」**（返回 `None`）——
/// 否则默认 48 会把宽屏档 64 顶掉，等于「不改设置也改变排版」。
fn reader_margins(settings: &GlobalSettings) -> ReaderMargins {
    let default = GlobalSettings::default();
    let x = settings.control_value(settings::KEY_MARGIN_X);
    let y = settings.control_value(settings::KEY_MARGIN_Y);
    // **只有「与核心默认不同」才算用户覆盖**。
    // 若把默认值也当覆盖：默认 48 会把宽屏档 64 顶掉（宽屏留白由 64 变 48），
    // 等于「不改设置也改变排版」。判定为覆盖后，默认情形走 `None` → 四档保持原样。
    ReaderMargins {
        x: (x >= 0 && x != default.control_value(settings::KEY_MARGIN_X)).then_some(x as u32),
        y: (y >= 0 && y != default.control_value(settings::KEY_MARGIN_Y)).then_some(y as u32),
    }
}

/// 阅读页当前几何（真实窗口尺寸 + 实测字体度量 + 工具条状态）。
fn current_reader_geometry(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    viewport_slot: &Arc<Mutex<MappedViewport>>,
    font_slot: &Arc<Mutex<PlatformFontMetrics>>,
) -> (MappedViewport, PlatformFontMetrics, bool) {
    let mut viewport = *lock(viewport_slot);
    if !viewport.is_usable() {
        let size = ui.window().size();
        let scale = ui.window().scale_factor().max(1.0);
        viewport = MappedViewport::new(
            (size.width as f32 / scale).round() as u32,
            (size.height as f32 / scale).round() as u32,
        )
        .with_scale_milli((scale * 1_000.0).round() as u32);
    }
    let measured = PlatformFontMetrics::from_px(
        ui.get_body_ascent().max(0.0).round() as u32,
        ui.get_body_descent().max(0.0).round() as u32,
    );
    let font = if measured.is_known() {
        measured
    } else {
        *lock(font_slot)
    };
    let toolbar_open = lock(state).project().reader.toolbar_open;
    (viewport, font, toolbar_open)
}

/// 从书架打开一本书（整行点击与程序化驱动 `NR_SHELF_OPEN` **共用同一函数**）。
#[allow(clippy::too_many_arguments)]
fn open_reader_from_shelf(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    reader: &Arc<Mutex<Option<ReadingSession>>>,
    settings_slot: &Arc<Mutex<GlobalSettings>>,
    viewport_slot: &Arc<Mutex<MappedViewport>>,
    font_slot: &Arc<Mutex<PlatformFontMetrics>>,
    db_path: &Path,
    selection: &str,
) {
    let (viewport, font, toolbar_open) =
        current_reader_geometry(ui, state, viewport_slot, font_slot);
    let loaded = lock(settings_slot).clone();
    let Some(session) = open_reader(
        ui,
        state,
        db_path,
        viewport,
        font,
        toolbar_open,
        &loaded,
        selection,
    ) else {
        return;
    };
    let book = session.runtime.book();
    log_line(&format!(
        "NR-OPEN selection={} book={} title={} encoding={} screen=reader",
        selection, book.book_id, book.title, book.encoding
    ));
    // 进入阅读页时投影一次背景（全局一张，不必每次重读图片）。
    refresh_background_ui(ui, state, db_path);
    *lock(reader) = Some(session);
    mutate_and_refresh(ui, state, |guard| {
        guard.set_screen(Screen::Reader);
    });
}

/// 清除某本书的全部阅读流水（V1.1；规格 HR3）。
///
/// **只删流水**：不动书籍 / 进度 / 书签。
pub fn clear_history_for_book(db_path: &Path, book_id: i64) -> String {
    let mut storage = match Storage::open(db_path) {
        Ok(storage) => storage,
        Err(error) => return format!("清除失败：{error}"),
    };
    if let Err(error) = storage.migrate() {
        return format!("清除失败：{error}");
    }
    match reading_storage::history::remove_by_book(storage.conn(), book_id) {
        Ok(count) => format!("已清除该书的 {count} 条阅读记录"),
        Err(error) => format!("清除失败：{error}"),
    }
}

/// 重新投影历史视图（清除流水 / 切换展开 / 切视图后调用）。
///
/// `status` 为 `Some` 时把它写进状态栏（用户操作的结果文案）。
fn refresh_history(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    status: Option<String>,
) {
    let (grouped, expanded) = {
        let guard = lock(state);
        (guard.history().grouped, guard.history_expanded().to_vec())
    };
    match crate::history_view::project_for_db(db_path, grouped, &expanded) {
        Ok(view) => {
            mutate_and_refresh(ui, state, |guard| {
                guard.set_history(view);
                if let Some(text) = status {
                    guard.set_status(text);
                }
            });
        }
        Err(message) => {
            mutate_and_refresh(ui, state, |guard| {
                guard.set_status(format!("读取阅读历史失败：{message}"));
            });
        }
    }
}

/// 写一条流水到存储层（失败转可读文案；调用方只记日志）。
fn history_record(
    db_path: &Path,
    input: &reading_storage::history::HistoryInput,
    now: i64,
) -> Result<i64, String> {
    let mut storage = Storage::open(db_path).map_err(|error| error.to_string())?;
    storage.migrate().map_err(|error| error.to_string())?;
    reading_storage::history::record(storage.conn(), input).map_err(|error| error.to_string())
}

/// 清除全部阅读历史（V1.1；规格 HR3）。
///
/// **只删流水**：不动书籍 / 进度 / 书签（由 `history::clear_all` 保证）。
pub fn clear_history(db_path: &Path) -> Result<usize, String> {
    let mut storage = Storage::open(db_path).map_err(|error| error.to_string())?;
    storage.migrate().map_err(|error| error.to_string())?;
    reading_storage::history::clear_all(storage.conn()).map_err(|error| error.to_string())
}

/// 清除单条阅读历史（V1.1；规格 HR3）。
pub fn clear_history_entry(db_path: &Path, id: i64) -> Result<bool, String> {
    let mut storage = Storage::open(db_path).map_err(|error| error.to_string())?;
    storage.migrate().map_err(|error| error.to_string())?;
    reading_storage::history::remove_one(storage.conn(), id).map_err(|error| error.to_string())
}

/// 写一条阅读历史流水（V1.1；规格 HR1）。
///
/// 记录的是**打开瞬间**的位置，不随后续阅读变化（设计稿 H1）。
/// 写失败**只记日志、不打断阅读** —— 历史是辅助信息，不是阅读的前提。
fn record_history(
    db_path: &Path,
    session: &ReadingSession,
    restored: Option<(u32, u64)>,
    now: i64,
) {
    let book = session.runtime.book();
    let page = session.runtime.page();
    let (chapter_index, byte_offset) = match (restored, page) {
        // 进度恢复：记录**保存时**的位置（用户上次读到哪）。
        (Some((chapter, offset)), _) => (chapter as i64, offset as i64),
        // 无保存进度：记录当前页起点；两者都取不到时记 0（首屏尚未排版）。
        (None, Some(page)) => (0, page.start_byte as i64),
        (None, None) => (0, 0),
    };
    let entry_kind = if restored.is_some() {
        reading_storage::history::EntryKind::ResumeProgress
    } else {
        reading_storage::history::EntryKind::FromShelf
    };
    // 来源信息从存储层读回（`OpenedBook` 不带 locator，规范只有 DB 有）。
    let source = history_source(db_path, book.book_id);
    let input = reading_storage::history::HistoryInput {
        book_id: book.book_id,
        book_title: book.title.clone(),
        opened_at: now,
        chapter_index,
        byte_offset,
        entry_kind,
        source_kind: source.0,
        source_locator: source.1,
        content_index_version: 0,
    };
    match history_record(db_path, &input, now) {
        Ok(id) => log_line(&format!(
            "NR-HISTORY recorded=1 id={id} book={} kind={} chapter={chapter_index} offset={byte_offset}",
            book.book_id,
            entry_kind.label()
        )),
        Err(message) => log_line(&format!(
            "NR-HISTORY recorded=0 book={} detail={message}",
            book.book_id
        )),
    }
}

/// 读回书籍的主来源（`source_kind`, `source_locator`）。
///
/// 读不到时回退到「桌面路径 + 空定位符」：历史仍要能写（缺失只是定位信息不全，
/// 不得因此丢掉整条流水）。
fn history_source(db_path: &Path, book_id: i64) -> (String, String) {
    let Ok(mut storage) = Storage::open(db_path) else {
        return ("desktop_path".to_string(), String::new());
    };
    if storage.migrate().is_err() {
        return ("desktop_path".to_string(), String::new());
    }
    let picked = reading_storage::books::list_book_sources(storage.conn(), book_id)
        .ok()
        .and_then(|sources| sources.into_iter().find(|item| item.is_primary))
        .or_else(|| {
            reading_storage::books::list_book_sources(storage.conn(), book_id)
                .ok()
                .and_then(|mut sources| {
                    if sources.is_empty() {
                        None
                    } else {
                        Some(sources.remove(0))
                    }
                })
        });
    match picked {
        Some(source) => (source.source_kind, source.source_locator),
        None => ("desktop_path".to_string(), String::new()),
    }
}

/// 打开阅读目标并建立阅读会话（含目录建立与重启恢复）。
fn open_reader(
    ui: &AppWindow,
    state: &Arc<Mutex<AppState>>,
    db_path: &Path,
    viewport: MappedViewport,
    font: PlatformFontMetrics,
    toolbar_open: bool,
    settings: &GlobalSettings,
    selection: &str,
) -> Option<ReadingSession> {
    let book = match open_book(db_path, Some(selection)) {
        Ok(book) => book,
        Err(message) => {
            mutate_and_refresh(ui, state, |guard| {
                guard.set_status(format!("阅读：{message}"));
            });
            return None;
        }
    };
    if !book.is_readable() {
        let status = format!("阅读：来源状态为 {}，请先在书架重新关联该 TXT", book.status);
        mutate_and_refresh(ui, state, |guard| {
            guard.set_status(status);
        });
        return None;
    }
    let now = import::now_unix();
    let toc = match chapters::ensure_toc(db_path, &book, now) {
        Ok(report) => {
            log_line(&format!(
                "NR-TOC-INDEX book={} origin={} chapters={} persisted={} index_version={}",
                book.book_id,
                report.toc.origin().as_str(),
                report.toc.len(),
                report.persisted_rows,
                report.index_version
            ));
            report.toc
        }
        Err(error) => {
            let status = format!("阅读：{}", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_status(status);
            });
            return None;
        }
    };
    let runtime = match ReaderRuntime::open(
        book.clone(),
        LayoutMetrics::DESKTOP,
        viewport,
        settings.typography(),
        font,
        toolbar_open,
    ) {
        Ok(runtime) => runtime,
        Err(error) => {
            let status = format!("阅读：{}", error.message());
            mutate_and_refresh(ui, state, |guard| {
                guard.set_status(status);
            });
            return None;
        }
    };
    let mut session = ReadingSession { runtime, toc };
    // 进度恢复结果：命中时 `entry_kind = ResumeProgress`，否则 `FromShelf`
    // （规格 HR1：进入方式如实记录，不推测）。
    // 只留**位置字段**（`saved` 之后会被 `describe()` 消费，不能整份持有）。
    let mut restored: Option<(u32, u64)> = None;
    match progress::load(db_path, session.runtime.book().book_id) {
        Ok(Some(saved)) => {
            match progress::restore_encoded(
                &session.runtime.book().path,
                &session.toc,
                &saved,
                session.runtime.book().encoding,
            ) {
                Ok(report) => {
                    let _ = session.jump_to(report.byte_offset);
                    restored = Some((saved.chapter_index, saved.byte_offset));
                    log_line(&report.as_log(session.runtime.book().book_id, Some(&saved)));
                    let text = format!(
                        "已恢复阅读位置：{}（{}）",
                        saved.describe(),
                        if report.fallback_to_chapter_start {
                            "未采用保存偏移，已回退到章节开头"
                        } else {
                            "按保存的字节偏移恢复"
                        }
                    );
                    mutate_and_refresh(ui, state, |guard| {
                        guard.set_progress_and_status(text.clone(), text);
                    });
                }
                Err(error) => {
                    log_line(&format!(
                        "NR-POS restored=1 error=1 detail={}",
                        error.message()
                    ));
                }
            }
        }
        Ok(None) => log_line(&format!(
            "NR-POS book={} restored=0 chapter=0 offset=0 fallback=0 anchor=none",
            session.runtime.book().book_id
        )),
        Err(error) => {
            log_line(&format!("NR-POS error=1 detail={}", error.message()));
        }
    }
    // 阅读历史流水（V1.1；规格 HR1）：**所有**打开路径都经由本函数，
    // 故在此写一次即可覆盖「书架打开 / 进度恢复」两类入口
    // （书签跳转、章节跳转是页内跳转，不重新打开会话，故不改写历史）。
    record_history(db_path, &session, restored, now);
    project_reader_outcome(
        ui,
        state,
        &session,
        &session
            .runtime
            .page()
            .map(PageOutcome::Ready)
            .unwrap_or(PageOutcome::EndOfBook {
                layout_id: session.runtime.layout_id(),
                cursor: 0,
                total_bytes: 0,
            }),
        "首屏",
    );
    project_toc(ui, state, &session, None);
    project_marks(ui, state, db_path, &session, None);
    project_encoding(ui, state, &session);
    Some(session)
}

/// 设置页视口高度（像素）：窗口逻辑高度减去页头高度。
fn settings_viewport_height(ui: &AppWindow) -> u32 {
    let size = ui.window().size();
    let scale = {
        let factor = ui.window().scale_factor();
        if factor > 0.0 {
            factor
        } else {
            1.0
        }
    };
    let height = (size.height as f32 / scale).round() as u32;
    height.saturating_sub(layout::PAGE_HEADER_HEIGHT)
}

/// 只更新状态栏文案（不触碰页面内容）。
fn set_status_text(ui: &AppWindow, state: &Arc<Mutex<AppState>>, prefix: &str, message: &str) {
    mutate_and_refresh(ui, state, |guard| {
        guard.set_status(format!("{prefix}：{message}"));
    });
}

/// 启动桌面应用（阻塞直到窗口关闭）。
pub fn run() -> Result<(), slint::PlatformError> {
    let metrics = LayoutMetrics::DESKTOP;
    let app_version = format!(
        "core {} · abi {}",
        reading_core::CORE_VERSION,
        reading_core::ABI_VERSION
    );
    let db_path = shelf::default_db_path();
    let global_settings = settings::load(&db_path).unwrap_or_else(|error| {
        eprintln!("全局设置不可读，使用核心默认值：{}", error.message());
        GlobalSettings::default()
    });
    log_line(&global_settings.state_log(0));

    // 阅读工具条**常驻**（设计 §5 S5）；`NR_READER_MENU=0` 可关闭，供程序化对照。
    let toolbar_open = !matches!(
        std::env::var(READER_MENU_ENV).ok().as_deref(),
        Some("0") | Some("false")
    );

    let state = Arc::new(Mutex::new(AppState::new(app_version)));
    {
        let mut guard = lock(&state);
        if let Some(screen) = start_screen_from_env() {
            guard.set_screen(screen);
        }
        guard.set_settings_view(settings::view_for(&db_path, &global_settings));
        guard.set_gesture_mode(global_settings.gesture_mode());
        guard.set_shelf_view(settings::load_shelf_view(&db_path));
        guard.set_shelf_sort(settings::load_shelf_sort(&db_path));
        guard.set_shortcuts(
            SHORTCUT_PREV.to_string(),
            SHORTCUT_NEXT.to_string(),
            SHORTCUT_ESCAPE.to_string(),
        );
        if toolbar_open {
            guard.toggle_reader_toolbar();
        }
        guard.set_status("就绪：正在加载本地书架…");
    }
    let settings_slot = Arc::new(Mutex::new(global_settings));
    // 说明块实测高度（行序号 → 像素）；由 Slint 回报，Rust 据此算content_height。
    let note_heights: Arc<Mutex<std::collections::HashMap<usize, u32>>> =
        Arc::new(Mutex::new(std::collections::HashMap::new()));

    let ui = AppWindow::new()?;
    // 启动即按**已保存的**边距设置投影（否则「重启后留白恢复成默认值」）。
    apply_layout_metrics_with_margins(&ui, &metrics, reader_margins(&lock(&settings_slot)));
    // 启动即注入配色：**优先自定义派生**（失败回落内置并如实记日志，
    // 不能因为配色读不出就让应用起不来）。
    // 启动即投影背景图（读失败回落纯色，不阻断启动）。
    if let Err(message) = crate::background_ops::load(&db_path) {
        log_line(&format!("NR-BG startup-load=0 detail={message}"));
    }

    match apply_custom_theme(&ui, &db_path, lock(&settings_slot).theme_dark()) {
        Ok(Some(report)) => log_line(&format!(
            "NR-THEME applied=1 custom=1 contrast={} passes={}",
            report.label(),
            report.passes
        )),
        Ok(None) => log_line("NR-THEME applied=1 custom=0 reason=not-set-or-disabled"),
        Err(message) => {
            log_line(&format!("NR-THEME applied=0 custom=0 detail={message}"));
            apply_palette(&ui, lock(&settings_slot).theme_dark());
        }
    }

    // ---- 分页运行时与视口状态（窗口映射后才取真实尺寸）----
    let reader: Arc<Mutex<Option<ReadingSession>>> = Arc::new(Mutex::new(None));
    let tracker = Arc::new(Mutex::new(ProgressTracker::new()));
    let viewport_slot: Arc<Mutex<MappedViewport>> = Arc::new(Mutex::new(MappedViewport::UNMAPPED));
    let font_slot: Arc<Mutex<PlatformFontMetrics>> =
        Arc::new(Mutex::new(PlatformFontMetrics::UNKNOWN));
    let idle_font_px = (lock(&settings_slot).reader().font_size_milli.max(1) + 999) / 1_000;
    let idle_font_px = idle_font_px as u32;
    apply_reader_typography(
        &ui,
        idle_font_px,
        idle_font_px.saturating_mul(3) / 2,
        lock(&settings_slot).reader().font_family.as_str(),
    );
    // 窗口映射完成/尺寸变化 → 以当前位置重新分页。
    ui.on_viewport_changed({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let viewport_slot = Arc::clone(&viewport_slot);
        let font_slot = Arc::clone(&font_slot);
        let weak = ui.as_weak();
        move |width, height| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let scale = ui.window().scale_factor().max(0.0);
            let viewport = MappedViewport::new(width.max(0.0) as u32, height.max(0.0) as u32)
                .with_scale_milli((scale * 1_000.0).round() as u32);
            {
                let mut slot = lock(&viewport_slot);
                *slot = viewport;
            }
            let font = PlatformFontMetrics::from_px(
                ui.get_body_ascent().max(0.0).round() as u32,
                ui.get_body_descent().max(0.0).round() as u32,
            );
            {
                let mut slot = lock(&font_slot);
                *slot = font;
            }
            // 设置页滚动受窗口尺寸影响：窗口变化时更新视口高度并夹紧滚动位置。
            {
                let viewport_height = height.max(0.0) as u32 - layout::PAGE_HEADER_HEIGHT;
                let mut guard = lock(&state);
                guard.set_settings_viewport(viewport_height);
            }
            {
                let snapshot = lock(&state).project();
                apply_snapshot(&ui, &snapshot);
            }
            let mut guard = lock(&reader);
            let Some(session) = guard.as_mut() else {
                return;
            };
            let mut reflow = None;
            if font.is_known() {
                match session.runtime.set_font_metrics(font) {
                    Ok(outcome) => reflow = Some(("字体度量", outcome)),
                    Err(error) => set_status_text(&ui, &state, "字体度量", &error.message()),
                }
            }
            match session.runtime.apply_viewport(viewport) {
                Ok(outcome) => reflow = Some(("窗口变化", outcome)),
                Err(error) => set_status_text(&ui, &state, "窗口变化", &error.message()),
            }
            if let Some((prefix, result)) = reflow {
                project_reader_outcome(&ui, &state, session, &result.outcome, prefix);
                project_toc(&ui, &state, session, None);
            }
        }
    });

    // ---- Slint → Rust：导航与顶栏 ----
    ui.on_navigate({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |index| {
            let changed = lock(&state).navigate(index);
            if changed {
                if let Some(ui) = weak.upgrade() {
                    refresh(&ui, &state);
                }
            }
        }
    });
    ui.on_theme_toggle({
        let state = Arc::clone(&state);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // 顶栏主题图标：明亮 ⇄ 暗黑（直接设定；「跟随系统」仍可在设置页选择）。
            let target = if lock(&settings_slot).theme_dark() {
                "light"
            } else {
                "dark"
            };
            apply_settings_value(
                &ui,
                &state,
                &db_path,
                &settings_slot,
                None,
                settings::KEY_THEME,
                SettingsChange::Text(target.to_string()),
            );
        }
    });
    ui.on_shortcuts_toggle({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let rows: Vec<ShortcutEntryView> = SHORTCUTS
                .iter()
                .map(|spec| ShortcutEntryView {
                    action: spec.action.to_string(),
                    keys: spec.keys.to_string(),
                    available: spec.implemented,
                })
                .collect();
            mutate_and_refresh(&ui, &state, |guard| {
                guard.open_shortcuts(rows.clone());
            });
        }
    });
    // 顶栏按钮提示（窗口顶层浮层）：只更新投影，不触碰阅读语义。
    ui.on_header_tip_request({
        let weak = ui.as_weak();
        move |text, anchor, prefer| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_header_tip_text(text.as_str().into());
            ui.set_header_tip_anchor_x(anchor as f32);
            ui.set_header_tip_prefer(prefer);
        }
    });
    ui.on_quit_requested(|| {
        let _ = slint::quit_event_loop();
    });

    // ---- 阅读页：工具条 / 翻页 / 进度条 / 面板 ----
    ui.on_toggle_reader_toolbar({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.toggle_reader_toolbar();
            });
            let mut guard = lock(&reader);
            if let Some(session) = guard.as_mut() {
                match session.runtime.toggle_menu() {
                    Ok(result) => {
                        project_reader_outcome(&ui, &state, session, &result.outcome, "工具条");
                        project_toc(&ui, &state, session, None);
                    }
                    Err(error) => set_status_text(&ui, &state, "工具条", &error.message()),
                }
            }
        }
    });
    ui.on_reader_prev_page({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut guard = lock(&reader);
            match guard.as_mut() {
                Some(session) => {
                    let _ = user_turns(&ui, &state, &db_path, session, &tracker, -1, "上一页");
                }
                None => mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("上一页：尚未打开书籍（请先在书架导入并打开 TXT）");
                }),
            }
        }
    });
    ui.on_reader_next_page({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut guard = lock(&reader);
            match guard.as_mut() {
                Some(session) => {
                    let _ = user_turns(&ui, &state, &db_path, session, &tracker, 1, "下一页");
                }
                None => mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("下一页：尚未打开书籍（请先在书架导入并打开 TXT）");
                }),
            }
        }
    });
    ui.on_reader_save_progress({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let guard = lock(&reader);
            match guard.as_ref() {
                Some(session) => save_current(&ui, &state, &db_path, session, &tracker, "保存进度"),
                None => mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("保存进度：尚未打开书籍");
                }),
            }
        }
    });
    ui.on_reader_progress_seek({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |ratio| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut guard = lock(&reader);
            match guard.as_mut() {
                Some(session) => {
                    seek_progress(&ui, &state, &db_path, session, &tracker, f64::from(ratio))
                }
                None => mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("进度跳转：尚未打开书籍");
                }),
            }
        }
    });
    ui.on_reader_immersive_toggle({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let target = !lock(&state).immersive();
            let mut guard = lock(&reader);
            match guard.as_mut() {
                Some(session) => apply_immersive(&ui, &state, &db_path, session, &tracker, target),
                None => mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("沉浸阅读：尚未打开书籍（请先在书架导入并打开 TXT）");
                }),
            }
        }
    });
    ui.on_reader_zone_hover({
        let state = Arc::clone(&state);
        let settings_slot = Arc::clone(&settings_slot);
        let floating_gen = Arc::new(AtomicU64::new(0));
        let weak = ui.as_weak();
        move |hovered| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let autohide = lock(&settings_slot).immersive_autohide();
            let gen = floating_gen.fetch_add(1, Ordering::SeqCst) + 1;
            if !autohide {
                // 关闭自动隐藏：浮出工具条常驻。
                let visible_now = lock(&state).floating_toolbar();
                if !visible_now {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_floating_toolbar(true);
                    });
                }
                return;
            }
            if hovered {
                let visible_now = lock(&state).floating_toolbar();
                if !visible_now {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_floating_toolbar(true);
                    });
                }
            } else {
                let weak = weak.clone();
                let state = Arc::clone(&state);
                let gen_slot = Arc::clone(&floating_gen);
                slint::Timer::single_shot(Duration::from_millis(FLOATING_HIDE_MS), move || {
                    if gen_slot.load(Ordering::SeqCst) != gen {
                        return;
                    }
                    let Some(ui) = weak.upgrade() else {
                        return;
                    };
                    let visible_now = lock(&state).floating_toolbar();
                    if visible_now {
                        mutate_and_refresh(&ui, &state, |guard| {
                            guard.set_floating_toolbar(false);
                        });
                    }
                });
            }
        }
    });
    ui.on_reader_options_toggle({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let guard = lock(&reader);
            match guard.as_ref() {
                Some(session) => open_options_dialog(&ui, &state, session),
                None => mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("选项：尚未打开书籍（请先在书架导入并打开 TXT）");
                }),
            }
        }
    });
    ui.on_toc_toggle({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.toggle_toc_panel();
            });
            if let Some(session) = lock(&reader).as_ref() {
                project_toc(&ui, &state, session, None);
            }
        }
    });
    ui.on_toc_scroll({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let weak = ui.as_weak();
        move |delta| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let guard = lock(&reader);
            let Some(session) = guard.as_ref() else {
                return;
            };
            let first = lock(&state).reader().toc_window_first as i64;
            let step = (TOC_WINDOW as i64) / 2;
            let next = (first + delta as i64 * step).max(0) as u32;
            project_toc(&ui, &state, session, Some(next));
        }
    });
    ui.on_toc_wheel({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let weak = ui.as_weak();
        move |delta| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let rows = if delta > 0.0 {
                1
            } else if delta < 0.0 {
                -1
            } else {
                return;
            };
            let guard = lock(&reader);
            let Some(session) = guard.as_ref() else {
                return;
            };
            let first = lock(&state).reader().toc_window_first as i64;
            let next = (first + rows).max(0) as u32;
            project_toc(&ui, &state, session, Some(next));
        }
    });
    ui.on_toc_seek({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let weak = ui.as_weak();
        move |pointer_y, track_height| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let guard = lock(&reader);
            let Some(session) = guard.as_ref() else {
                return;
            };
            if track_height <= 0.0 {
                return;
            }
            let ratio = (pointer_y / track_height).clamp(0.0, 1.0);
            let match_total = lock(&state).reader().toc_match_total;
            let visible = TOC_WINDOW.min(match_total);
            let max_first = match_total.saturating_sub(visible);
            let first = (ratio * max_first as f32).round() as u32;
            project_toc(&ui, &state, session, Some(first));
        }
    });
    ui.on_toc_search_edited({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let weak = ui.as_weak();
        move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_toc_search(text.as_str());
            });
            if let Some(session) = lock(&reader).as_ref() {
                project_toc(&ui, &state, session, None);
            }
        }
    });
    ui.on_chapter_jump({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |sequence| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Ok(sequence) = sequence.as_str().trim().parse::<u32>() else {
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("章节跳转：章节序号非法，本次请求已忽略");
                });
                return;
            };
            let mut guard = lock(&reader);
            if let Some(session) = guard.as_mut() {
                if let Err(error) =
                    jump_to_chapter(&ui, &state, &db_path, session, &tracker, sequence)
                {
                    set_status_text(&ui, &state, "章节跳转", &error.message());
                }
            }
        }
    });
    ui.on_marks_toggle({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.toggle_marks_panel();
            });
            if let Some(session) = lock(&reader).as_ref() {
                project_marks(&ui, &state, &db_path, session, None);
            }
        }
    });
    ui.on_marks_scroll({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |delta| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let guard = lock(&reader);
            let Some(session) = guard.as_ref() else {
                return;
            };
            let first = lock(&state).reader().mark_window_first as i64;
            let step = (bookmarks::MARKS_PER_PAGE as i64) / 2;
            let next = (first + delta as i64 * step).max(0) as u32;
            project_marks(&ui, &state, &db_path, session, Some(next));
        }
    });
    ui.on_mark_search_edited({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_mark_search(text.as_str());
            });
            if let Some(session) = lock(&reader).as_ref() {
                project_marks(&ui, &state, &db_path, session, None);
            }
        }
    });
    ui.on_mark_add({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let guard = lock(&reader);
            if let Some(session) = guard.as_ref() {
                add_mark_at_current(&ui, &state, &db_path, session, None);
            }
        }
    });
    ui.on_mark_select({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let id = id.as_str().trim().to_string();
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_mark_selected(id);
            });
            if let Some(session) = lock(&reader).as_ref() {
                project_marks(&ui, &state, &db_path, session, None);
            }
        }
    });
    ui.on_mark_jump({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Ok(id) = id.as_str().trim().parse::<i64>() else {
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("书签跳转：书签标识非法，本次请求已忽略");
                });
                return;
            };
            let mut guard = lock(&reader);
            if let Some(session) = guard.as_mut() {
                jump_to_mark(&ui, &state, &db_path, session, &tracker, id);
            }
        }
    });
    ui.on_mark_rename({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |title| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let selected = lock(&state).mark_selected().to_string();
            let Ok(id) = selected.trim().parse::<i64>() else {
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("重命名：请先选中一个书签");
                });
                return;
            };
            let guard = lock(&reader);
            if let Some(session) = guard.as_ref() {
                rename_selected_mark(&ui, &state, &db_path, session, id, title.as_str());
            }
        }
    });
    // S7：删除书签为**行内两段确认**（第一次点击进入待确认态，第二次才真正删除）。
    ui.on_mark_delete({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let id = id.as_str().trim().to_string();
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_mark_delete_pending(id);
            });
            if let Some(session) = lock(&reader).as_ref() {
                project_marks(&ui, &state, &db_path, session, None);
            }
        }
    });
    ui.on_mark_delete_confirm({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let Ok(id) = id.as_str().trim().parse::<i64>() else {
                return;
            };
            let guard = lock(&reader);
            if let Some(session) = guard.as_ref() {
                delete_mark(&ui, &state, &db_path, session, id);
            }
        }
    });
    ui.on_mark_delete_cancel({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_mark_delete_pending(String::new());
            });
            if let Some(session) = lock(&reader).as_ref() {
                project_marks(&ui, &state, &db_path, session, None);
            }
        }
    });
    ui.on_rename_text_edited({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_mark_rename_text(text.as_str());
            });
        }
    });
    ui.on_overlay_click({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                // 点击面板外：关闭目录 / 书签面板（O4）。
                guard.set_toc_open(false);
                guard.toggle_marks_panel();
                if guard.reader().marks_open {
                    guard.toggle_marks_panel();
                }
            });
        }
    });

    // ---- 弹窗与 Toast ----
    ui.on_dialog_cancel({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.close_dialog();
            });
        }
    });
    ui.on_dialog_choice_apply({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if lock(&state).dialog_kind() == 7 {
                let sync = lock(&settings_slot).sync().clone();
                mutate_and_refresh(&ui, &state, |guard| guard.close_dialog());
                if !sync.enabled || !sync.is_ready() {
                    set_status_text(&ui, &state, "同步", "WebDAV 未启用或配置不完整");
                    return;
                }
                let mode = match index {
                    0 => crate::webdav_ops::SyncMode::Pull,
                    1 => crate::webdav_ops::SyncMode::PullProgressOnly,
                    2 => crate::webdav_ops::SyncMode::PullBooksOnly,
                    3 => crate::webdav_ops::SyncMode::Push,
                    _ => crate::webdav_ops::SyncMode::Both,
                };
                match crate::webdav_ops::sync_mode(&db_path, &sync.webdav(), mode) {
                    Ok(report) => {
                        if mode != crate::webdav_ops::SyncMode::Push {
                            refresh_shelf_now(&ui, &state, &db_path);
                        }
                        set_status_text(&ui, &state, "同步", &report.summary());
                    }
                    Err(message) => set_status_text(&ui, &state, "同步", &message),
                }
                return;
            }
            let rows = lock(&state).dialog().choice_rows.clone();
            let Some(row) = rows.get(index.max(0) as usize) else {
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("选项：选择无效，本次请求已忽略");
                });
                return;
            };
            let encoding = crate::pagination::parse_encoding(row.name.as_str());
            let mut guard = lock(&reader);
            match guard.as_mut() {
                Some(session) => {
                    apply_encoding_override(&ui, &state, &db_path, session, &tracker, encoding)
                }
                None => mutate_and_refresh(&ui, &state, |guard| {
                    guard.close_dialog();
                    guard.set_status("选项：尚未打开书籍".to_string());
                }),
            }
        }
    });
    ui.on_toast_action_clicked({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let action = lock(&state).toast_action().to_string();
            match action.as_str() {
                // 当前唯一带动作的 Toast：提示已移出（动作 = 重新打开书架查看）。
                "shelf" => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_screen(Screen::Shelf);
                        guard.set_status("已回到书架");
                    });
                }
                _ => {}
            }
        }
    });

    // ---- 设置 ----
    // 设置页滚动：三条入口（滚轮 / 键盘 / 滚动条拖动）都走这里（Rust 计算 + 夹紧）。
    let settings_scroll_entry = {
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |delta: Option<i64>, ratio: Option<f64>| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let viewport = settings_viewport_height(&ui);
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_settings_viewport(viewport);
                match (delta, ratio) {
                    (Some(delta), _) => guard.scroll_settings_by(delta),
                    (None, Some(ratio)) => guard.scroll_settings_to(ratio),
                    _ => {}
                }
            });
        }
    };
    // 设置页下拉框：点击字段展开/收起（与书架排序下拉同一交互）。
    ui.on_settings_select_toggle({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |key| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.toggle_settings_select(key.as_str());
            });
        }
    });
    ui.on_settings_select_close({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.close_settings_select();
            });
        }
    });
    ui.on_settings_scroll_by({
        let entry = settings_scroll_entry.clone();
        move |delta| {
            entry(Some(delta as i64), None);
        }
    });
    ui.on_settings_scroll_to({
        let entry = settings_scroll_entry.clone();
        move |ratio| {
            entry(None, Some(f64::from(ratio)));
        }
    });
    // 说明块实测高度回报（2026-10-04 主人要求「按内容定高」）：
    // Slint 用 `Text.preferred-height` 算出真实高度回报，Rust 据此替换固定估算
    // 并重算整页 content_height。**高度相同则不动**，避免「回报→重排→再回报」抖动。
    ui.on_settings_note_height({
        let state = Arc::clone(&state);
        let settings_slot = Arc::clone(&settings_slot);
        let note_heights = Arc::clone(&note_heights);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |index, height_px| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let height = (height_px.max(0.0).round()) as u32;
            let index = index.max(0) as usize;
            let mut guard_heights = lock(&note_heights);
            if guard_heights.get(&index) == Some(&height) {
                return;
            }
            guard_heights.insert(index, height);
            let snapshot = guard_heights.clone();
            drop(guard_heights);
            let view = settings::view_with_note_heights(&db_path, &lock(&settings_slot), &snapshot);
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_settings_view(view.clone());
            });
        }
    });
    // 文件选择器（`settings_cycle` 的背景图动作要用它选图片，故提到此处）。
    let picker: Arc<dyn FilePicker> = Arc::from(import::picker_from_env());

    ui.on_settings_cycle({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let settings_slot = Arc::clone(&settings_slot);
        let picker = Arc::clone(&picker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |key| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let key = key.as_str().to_string();
            // 阶段 0：同步包导出/导入（按 key 分派；`.slint` 只转发 key）。
            if key == settings::KEY_WEBDAV_CONFIG {
                let config = lock(&settings_slot).sync().clone();
                ui.set_webdav_initial_enabled(config.enabled);
                ui.set_webdav_initial_url(config.base_url.as_str().into());
                ui.set_webdav_initial_user(config.username.as_str().into());
                ui.set_webdav_initial_password(config.password.as_str().into());
                ui.set_webdav_initial_remote_progress(
                    config.progress == settings::PROGRESS_REMOTE_IF_NEWER,
                );
                ui.set_webdav_test_status("".into());
                ui.set_webdav_dialog_open(true);
                return;
            }
            if key == settings::KEY_WEBDAV_SYNC {
                let sync = lock(&settings_slot).sync().clone();
                if !sync.enabled {
                    set_status_text(&ui, &state, "WebDAV", "WebDAV 未启用：当前按离线模式运行");
                    return;
                }
                if !sync.is_ready() {
                    set_status_text(
                        &ui,
                        &state,
                        "WebDAV",
                        "请先填写 HTTPS 地址与用户名（密码按需填写）",
                    );
                    return;
                }
                match crate::webdav_ops::sync(&db_path, &sync.webdav()) {
                    Ok(report) => {
                        refresh_shelf_now(&ui, &state, &db_path);
                        set_status_text(&ui, &state, "WebDAV", &report.summary());
                    }
                    Err(message) => set_status_text(&ui, &state, "WebDAV", &message),
                }
                return;
            }
            if key == settings::KEY_SYNC_EXPORT || key == settings::KEY_SYNC_IMPORT {
                let picked = match picker.pick_directory() {
                    Ok(Some(path)) => path,
                    Ok(None) => return,
                    Err(error) => {
                        set_status_text(&ui, &state, "同步", &error.to_string());
                        return;
                    }
                };
                let outcome = if key == settings::KEY_SYNC_EXPORT {
                    crate::sync_ops::export(&db_path, &picked).map(|(path, report)| {
                        format!(
                            "已导出到 {}（{} 本书，{} 个文件）；原始 TXT 未被修改",
                            path.display(),
                            report.books_exported,
                            report.book_files_copied
                        )
                    })
                } else {
                    crate::sync_ops::import(&db_path, &picked).map(|(_path, report)| {
                        let conflict_note = if report.conflicts.is_empty() {
                            String::new()
                        } else {
                            format!("；冲突/跳过 {} 项", report.conflicts.len())
                        };
                        format!("导入完成（{}）{}", report.summary(), conflict_note)
                    })
                };
                match outcome {
                    Ok(message) => {
                        if key == settings::KEY_SYNC_IMPORT {
                            refresh_shelf_now(&ui, &state, &db_path);
                        }
                        if let Ok(fresh) = settings::load(&db_path) {
                            *lock(&settings_slot) = fresh;
                        }
                        set_status_text(&ui, &state, "同步", &message);
                        refresh(&ui, &state);
                    }
                    Err(message) => {
                        set_status_text(&ui, &state, "同步", &message);
                    }
                }
                return;
            }
            // V1.1：「启用自定义配色」开关走自己的表（`reader_theme_custom`），
            // **不进** `GlobalSettings` 的普通字段路径。
            if key == settings::KEY_CUSTOM_THEME {
                let next = !lock(&settings_slot).toggle_value(&key);
                match write_theme_enabled(&db_path, next) {
                    Ok(()) => {
                        if let Ok(fresh) = settings::load(&db_path) {
                            *lock(&settings_slot) = fresh;
                        }
                        let dark = lock(&settings_slot).theme_dark();
                        let suffix = match apply_custom_theme(&ui, &db_path, dark) {
                            Ok(Some(report)) if !report.passes => {
                                format!("（{}）", report.warning())
                            }
                            Ok(Some(report)) => format!("（对比度 {}）", report.label()),
                            Ok(None) => String::new(),
                            Err(message) => format!("（配色注入失败：{message}）"),
                        };
                        set_status_text(
                            &ui,
                            &state,
                            "自定义配色",
                            &format!(
                                "自定义配色已{}；其余语义色由程序派生{}",
                                if next {
                                    "开启"
                                } else {
                                    "关闭（回到内置明/暗）"
                                },
                                suffix
                            ),
                        );
                    }
                    Err(message) => {
                        set_status_text(&ui, &state, "自定义配色", &message);
                    }
                }
                refresh(&ui, &state);
                return;
            }
            // V1.1：背景图动作行（按 key 分派；`.slint` 只转发 key）。
            if key == settings::KEY_BACKGROUND_PICK {
                pick_background(&ui, &state, &settings_slot, &picker, &db_path);
                refresh(&ui, &state);
                return;
            }
            if key == settings::KEY_BACKGROUND_CLEAR {
                let outcome = crate::background_ops::clear(&db_path, import::now_unix());
                set_status_text(
                    &ui,
                    &state,
                    "背景图",
                    &match outcome {
                        Ok(()) => "已清除背景图（原图未被改动）".to_string(),
                        Err(message) => message,
                    },
                );
                if let Ok(fresh) = settings::load(&db_path) {
                    *lock(&settings_slot) = fresh;
                }
                refresh_background_ui(&ui, &state, &db_path);
                refresh(&ui, &state);
                return;
            }
            // V1.1：缩放口径（枚举）。
            if key == settings::KEY_BACKGROUND_FIT {
                let current = lock(&settings_slot)
                    .background()
                    .map(|record| record.fit_mode)
                    .unwrap_or(reading_storage::background::FitMode::Cover);
                let all = reading_storage::background::FitMode::all();
                let next = match all.iter().position(|fit| *fit == current) {
                    Some(index) => all[(index + 1) % all.len()],
                    None => all[0],
                };
                let outcome =
                    crate::background_ops::set_fit_mode(&db_path, next, import::now_unix());
                if let Ok(fresh) = settings::load(&db_path) {
                    *lock(&settings_slot) = fresh;
                }
                refresh_background_ui(&ui, &state, &db_path);
                set_status_text(
                    &ui,
                    &state,
                    "背景图",
                    &match outcome {
                        Ok(view) => format!("背景缩放：{}", next.label()),
                        Err(message) => message,
                    },
                );
                refresh(&ui, &state);
                return;
            }
            let mut guard = lock(&reader);
            let session = guard.as_mut();
            apply_settings_value(
                &ui,
                &state,
                &db_path,
                &settings_slot,
                session,
                &key,
                SettingsChange::Delta(1),
            );
        }
    });
    ui.on_settings_set_int({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |key, value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let key = key.as_str().to_string();
            let mut guard = lock(&reader);
            let session = guard.as_mut();
            apply_settings_value(
                &ui,
                &state,
                &db_path,
                &settings_slot,
                session,
                &key,
                SettingsChange::ControlInt(value),
            );
        }
    });
    ui.on_settings_set_text({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |key, value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let key = key.as_str().to_string();
            let raw_value = value.as_str().to_string();
            let value = raw_value.trim().to_string();

            // V1.1：基色字段（`kind = 8`）写入 `reader_theme_custom` 后**立即重算派生**，
            // 让用户当场看到效果；校验与写入都在 Rust（界面不解析颜色）。
            if is_custom_theme_base_key(&key) {
                match write_theme_base(&db_path, &key, &value) {
                    Ok(()) => {
                        // 重载设置（拿到新快照）并重新注入配色。
                        if let Ok(fresh) = settings::load(&db_path) {
                            *lock(&settings_slot) = fresh;
                        }
                        let dark = lock(&settings_slot).theme_dark();
                        let report = apply_custom_theme(&ui, &db_path, dark);
                        let suffix = match report {
                            Ok(Some(report)) if !report.passes => {
                                format!("（{}）", report.warning())
                            }
                            Ok(Some(report)) => format!("（对比度 {}）", report.label()),
                            Ok(None) => String::new(),
                            Err(message) => format!("（配色注入失败：{message}）"),
                        };
                        set_status_text(&ui, &state, "自定义配色", &format!("已更新{suffix}"));
                        refresh(&ui, &state);
                    }
                    Err(message) => {
                        // 非法色值：**保留原值**并如实报错（不回退成默认色）。
                        set_status_text(&ui, &state, "自定义配色", &message);
                        refresh(&ui, &state);
                    }
                }
                return;
            }

            // 阶段 1：WebDAV 文本字段（地址/用户名/密码）不做整数解析。
            if key == settings::KEY_WEBDAV_URL
                || key == settings::KEY_WEBDAV_USER
                || key == settings::KEY_WEBDAV_PASSWORD
            {
                let mut guard = lock(&reader);
                let session = guard.as_mut();
                apply_settings_value(
                    &ui,
                    &state,
                    &db_path,
                    &settings_slot,
                    session,
                    &key,
                    SettingsChange::Text(if key == settings::KEY_WEBDAV_PASSWORD {
                        raw_value
                    } else {
                        value
                    }),
                );
                return;
            }

            // V1.1：遮罩强度存自己的表（`reader_background.scrim_permille`）。
            if key == settings::KEY_BACKGROUND_SCRIM {
                let permille = match value.parse::<i32>() {
                    Ok(number) => number.clamp(0, 1000),
                    Err(_) => {
                        set_status_text(&ui, &state, "背景图", &format!("`{value}` 不是整数"));
                        refresh(&ui, &state);
                        return;
                    }
                };
                let outcome =
                    crate::background_ops::set_scrim(&db_path, permille as i64, import::now_unix());
                if let Ok(fresh) = settings::load(&db_path) {
                    *lock(&settings_slot) = fresh;
                }
                refresh_background_ui(&ui, &state, &db_path);
                set_status_text(
                    &ui,
                    &state,
                    "背景图",
                    &match outcome {
                        Ok(_) => format!("背景遮罩：{}%", permille / 10),
                        Err(message) => message,
                    },
                );
                refresh(&ui, &state);
                return;
            }

            // 数值框：非整数输入如实报错并恢复原值（重新投影即为恢复）。
            let Ok(number) = value.parse::<i32>() else {
                set_status_text(&ui, &state, "设置", &format!("`{value}` 不是整数"));
                refresh(&ui, &state);
                return;
            };
            let mut guard = lock(&reader);
            let session = guard.as_mut();
            apply_settings_value(
                &ui,
                &state,
                &db_path,
                &settings_slot,
                session,
                &key,
                SettingsChange::ControlInt(number),
            );
        }
    });
    ui.on_settings_set_index({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |key, index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let key = key.as_str().to_string();
            let mut guard = lock(&reader);
            let session = guard.as_mut();
            apply_settings_value(
                &ui,
                &state,
                &db_path,
                &settings_slot,
                session,
                &key,
                SettingsChange::OptionIndex(index),
            );
        }
    });
    ui.on_settings_toggle({
        let state = Arc::clone(&state);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |key, checked| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let key = key.as_str().to_string();
            apply_settings_value(
                &ui,
                &state,
                &db_path,
                &settings_slot,
                None,
                &key,
                SettingsChange::ControlInt(i32::from(checked)),
            );
        }
    });
    ui.on_settings_clear_index({
        let state = Arc::clone(&state);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match shelf_ops::index_clear_preview(&db_path) {
                Ok(preview) => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.open_confirm(
                            "clear-index",
                            "",
                            "清理可重建索引",
                            preview.dialog_body(),
                            "备份建议：先复制 library.db 再清理；清理不会触碰原始 TXT。",
                            "",
                            "清理索引",
                            true,
                        );
                    });
                }
                Err(error) => set_status_text(&ui, &state, "清理索引", &error.to_string()),
            }
        }
    });

    // ---- 键盘 / 滚轮 ----
    ui.on_key_input({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |key_text, scope_focus_lost| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if key_text == input::escape_key_text() {
                // Esc：先关弹窗 → 再退出沉浸 → 最后关闭面板（O4）。
                if lock(&state).dialog_kind() != 0 {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.close_dialog();
                    });
                    return;
                }
                if lock(&state).immersive() {
                    let mut guard = lock(&reader);
                    match guard.as_mut() {
                        Some(session) => {
                            apply_immersive(&ui, &state, &db_path, session, &tracker, false)
                        }
                        None => mutate_and_refresh(&ui, &state, |guard| {
                            guard.set_immersive(false);
                        }),
                    }
                    return;
                }
                let mut changed = false;
                mutate_and_refresh(&ui, &state, |guard| {
                    if guard.reader().toc_open {
                        guard.set_toc_open(false);
                        changed = true;
                    } else if guard.reader().marks_open {
                        guard.toggle_marks_panel();
                        changed = true;
                    }
                });
                if changed {
                    log_line("NR-INPUT kind=key key=escape intent=close-panel");
                }
                return;
            }
            if key_text == input::immersive_toggle_key_text() {
                // F11：切换沉浸阅读（进入 / 退出）——与工具条按钮、Esc 同一入口。
                // 文本输入框聚焦时不触发（避免与重命名输入冲突）。
                if input::text_input_focused(scope_focus_lost, lock(&state).reader().marks_open) {
                    return;
                }
                if lock(&state).dialog_kind() != 0 {
                    return;
                }
                let target = !lock(&state).immersive();
                let mut guard = lock(&reader);
                match guard.as_mut() {
                    Some(session) => {
                        apply_immersive(&ui, &state, &db_path, session, &tracker, target)
                    }
                    None => mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_immersive(target);
                    }),
                }
                log_line(&format!(
                    "NR-INPUT kind=key key=f11 intent=toggle-immersive immersive={}",
                    u8::from(target)
                ));
                return;
            }
            let marks_open = lock(&state).reader().marks_open;
            let text_input_focused = input::text_input_focused(scope_focus_lost, marks_open);
            dispatch_key_input(
                &ui,
                &state,
                &db_path,
                &reader,
                &tracker,
                key_text.as_str(),
                text_input_focused,
            );
        }
    });
    ui.on_wheel_input({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |delta_x, delta_y| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            dispatch_wheel_input(&ui, &state, &db_path, &reader, &tracker, delta_x, delta_y);
        }
    });

    // ---- 后台结果回到 UI 线程 ----
    let bridge = Arc::new(UiBridge::new(
        Arc::clone(&state),
        Arc::new(SlintEventLoopExecutor),
        Arc::new({
            let weak = ui.as_weak();
            move |snapshot: UiSnapshot| {
                if let Some(ui) = weak.upgrade() {
                    apply_snapshot(&ui, &snapshot);
                }
            }
        }),
    ));
    bridge.project_now();

    // 书架后台任务：先校正来源状态（只动状态列），再做书架读取。
    let (channel, worker) = JobChannel::start(
        Arc::clone(&bridge),
        Box::new(source_status::shelf_job_with_source_check),
    );
    let channel = Arc::new(channel);

    // ---- 导入与失效重新关联（选择器可注入；系统对话框本身是模态的）----

    ui.on_shelf_import({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let picker = Arc::clone(&picker);
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // S11：导入中界面按真实步骤投影（当前导入链是单文件同步流程，
            // 完成前界面不重绘；此处如实投影状态，供异步化后直接复用）。
            let steps = vec![
                StepRowView {
                    label: "读取文件".to_string(),
                    state: 1,
                },
                StepRowView {
                    label: "校验与指纹".to_string(),
                    state: 1,
                },
                StepRowView {
                    label: "写入书架".to_string(),
                    state: 0,
                },
                StepRowView {
                    label: "建立索引（首次打开时）".to_string(),
                    state: 0,
                },
            ];
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_status(
                    "导入：正在等待文件选择（只接受 .txt；校验失败不会留下半成品记录）",
                );
                guard.set_import_view(ImportView {
                    file: String::new(),
                    size: String::new(),
                    percent: 0,
                    steps: steps.clone(),
                    note: "导入完成后才能继续；取消对话框不会留下任何记录。".to_string(),
                });
            });
            let result = import::run_import_flow(&db_path, picker.as_ref(), import::now_unix());
            match &result {
                Ok(import::ImportFlow::Imported(report)) => {
                    // V1.1（设计稿 C7）：**单文件导入直接归入当前分类**。
                    // 归属口径与分类选择一致：空串 = 根「全部书籍」、`-1` = 仅未分类
                    // ⇒ 两者都**不写归属**；仅**正数**（真实分类 id）才写入。
                    // 复用批量导入的 `assign_category`（同一写入路径与同一错误文案）。
                    let scope = lock(&state).shelf_category().trim().to_string();
                    if let Ok(category_id) = scope.parse::<i64>() {
                        if category_id > 0 {
                            if let Some(error) = crate::batch_import::assign_category(
                                &db_path,
                                report.book_id,
                                category_id,
                                import::now_unix(),
                            ) {
                                // 导入本身已成功（书已在书架）；归类失败如实回显，不谎报成功。
                                mutate_and_refresh(&ui, &state, |guard| {
                                    guard.set_status(error);
                                });
                            }
                        }
                    }
                    let file = report
                        .path
                        .file_name()
                        .map(|name| name.to_string_lossy().to_string())
                        .unwrap_or_default();
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_import_view(ImportView {
                            file,
                            size: shelf::human_size(report.size),
                            percent: 100,
                            steps: vec![
                                StepRowView {
                                    label: "读取文件".to_string(),
                                    state: 2,
                                },
                                StepRowView {
                                    label: "校验与指纹".to_string(),
                                    state: 2,
                                },
                                StepRowView {
                                    label: "写入书架".to_string(),
                                    state: 2,
                                },
                                StepRowView {
                                    label: "建立索引（首次打开时）".to_string(),
                                    state: 0,
                                },
                            ],
                            note: "导入完成后才能继续。".to_string(),
                        });
                        guard.set_status(import::status_text_for(&result));
                        guard.set_screen(Screen::Shelf);
                    });
                }
                Ok(import::ImportFlow::Cancelled) => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_status(import::status_text_for(&result));
                    });
                }
                Err(error) => {
                    // S12：错误页用用户语言 + 可折叠技术详情（错误码 / 路径 / 判定说明）。
                    let path = error
                        .path
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "（无路径）".to_string());
                    let details = format!(
                        "错误码：{}\n路径：{path}\n判定说明：{}",
                        error.kind.code(),
                        error.message()
                    );
                    let (title, reason) = match error.kind {
                        import::ImportErrorKind::NotTxt => (
                            "这不是一个 TXT 文件",
                            "本版本只支持单个 .txt 文件；请选择 TXT 后重试。",
                        ),
                        import::ImportErrorKind::MissingFile => {
                            ("找不到所选文件", "文件可能已被移动或删除；请重新选择。")
                        }
                        import::ImportErrorKind::EmptyFile => (
                            "这个文件是空的",
                            "0 字节的文件没有可阅读内容；请换一个文件。",
                        ),
                        import::ImportErrorKind::Unreadable => {
                            ("这个文件打不开", "可能是权限问题；请检查文件权限后重试。")
                        }
                        import::ImportErrorKind::NoPicker
                        | import::ImportErrorKind::PickerFailed => (
                            "无法打开文件选择对话框",
                            "系统里没有可用的文件对话框程序；请安装 zenity 或 kdialog 后重试。",
                        ),
                        _ => (
                            "导入未完成",
                            "文件校验或写入书架时出现问题；未创建任何书架记录。",
                        ),
                    };
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_error_view(
                            title.to_string(),
                            reason.to_string(),
                            details.clone(),
                        );
                        guard.set_status(format!(
                            "导入失败 · 未创建书架记录（{}）",
                            error.kind.code()
                        ));
                        guard.set_screen(Screen::Error);
                    });
                }
            }
            submit_shelf_refresh(&state, &channel, &db_path);
        }
    });
    ui.on_import_retry({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // 重新选择文件：回到书架后再触发导入（等价于点「导入 TXT…」）。
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_screen(Screen::Shelf);
                guard.set_status("请重新点击「导入 TXT…」选择文件");
            });
        }
    });
    ui.on_import_back({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_screen(Screen::Shelf);
                guard.set_status("已返回书架");
            });
        }
    });

    // 书架整行「阅读」：按书籍 id 打开（与启动驱动 `NR_READER_BOOK` 同一函数）。
    ui.on_shelf_open_book({
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let settings_slot = Arc::clone(&settings_slot);
        let viewport_slot = Arc::clone(&viewport_slot);
        let font_slot = Arc::clone(&font_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |book_id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            open_reader_from_shelf(
                &ui,
                &state,
                &reader,
                &settings_slot,
                &viewport_slot,
                &font_slot,
                &db_path,
                book_id.as_str(),
            );
        }
    });
    ui.on_shelf_search_edited({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_shelf_search(text.as_str());
            });
        }
    });
    ui.on_shelf_view_set({
        let state = Arc::clone(&state);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |view| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_shelf_view(view);
            });
            if let Err(error) = settings::save_shelf_view(&db_path, view, import::now_unix()) {
                set_status_text(&ui, &state, "书架视图", &error.message());
            }
        }
    });
    ui.on_shelf_sort_set({
        let state = Arc::clone(&state);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let sort = {
                let mut guard = lock(&state);
                guard.set_shelf_sort(index);
                guard.shelf_sort()
            };
            refresh(&ui, &state);
            if let Err(error) = settings::save_shelf_sort(&db_path, sort, import::now_unix()) {
                set_status_text(&ui, &state, "书架排序", &error.message());
            }
        }
    });
    ui.on_shelf_sort_cycle({
        let state = Arc::clone(&state);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let sort = {
                let mut guard = lock(&state);
                guard.cycle_shelf_sort();
                guard.shelf_sort()
            };
            refresh(&ui, &state);
            if let Err(error) = settings::save_shelf_sort(&db_path, sort, import::now_unix()) {
                set_status_text(&ui, &state, "书架排序", &error.message());
            }
        }
    });
    ui.on_shelf_row_menu({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // 「…」按钮切换显隐：再次点击同一行即收起。
            let same = lock(&state).shelf_menu_index() == index;
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_shelf_menu_index(if same { -1 } else { index });
            });
        }
    });
    ui.on_shelf_row_action({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let picker = Arc::clone(&picker);
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move |action, id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let action = action.as_str().to_string();
            let id_text = id.as_str().to_string();
            let Ok(book_id) = id_text.trim().parse::<i64>() else {
                set_status_text(&ui, &state, "行操作", "书籍标识非法，本次请求已忽略");
                return;
            };
            let title = lock(&state)
                .shelf_rows()
                .iter()
                .find(|row| row.id == id_text)
                .map(|row| row.title.clone())
                .unwrap_or_else(|| format!("book_id={book_id}"));
            match action.as_str() {
                "toggle-sync" => {
                    let mut storage = match reading_storage::Storage::open(&db_path) {
                        Ok(storage) => storage,
                        Err(error) => {
                            set_status_text(&ui, &state, "同步范围", &format!("打开数据库失败：{error}"));
                            return;
                        }
                    };
                    let mut store = match reading_storage::sync::SyncStore::open(Some(&db_path)) {
                        Ok(store) => store,
                        Err(error) => {
                            set_status_text(&ui, &state, "同步范围", &format!("读取同步状态失败：{error}"));
                            return;
                        }
                    };
                    let excluded = reading_storage::sync::is_book_excluded(&store, storage.conn(), book_id)
                        .unwrap_or(false);
                    let result = reading_storage::sync::set_book_excluded(
                        &mut store,
                        storage.conn(),
                        book_id,
                        !excluded,
                    )
                    .and_then(|_| store.save());
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_shelf_menu_index(-2);
                        guard.set_status(match result {
                            Ok(()) if !excluded => format!("已将「{title}」设为仅本地：不上传文件与阅读进度"),
                            Ok(()) => format!("已恢复「{title}」的同步"),
                            Err(error) => format!("同步范围设置失败：{error}"),
                        });
                    });
                    submit_shelf_refresh(&state, &channel, &db_path);
                }
                "relink" => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_shelf_menu_index(-2);
                        guard.set_status("重新关联：请选择同一本书的 TXT；内容不一致时不会写入，进度与书签保留");
                    });
                    let result = source_status::relink_flow(
                        &db_path,
                        book_id,
                        picker.as_ref(),
                        source_status::DEFAULT_RELINK_DECISION,
                        import::now_unix(),
                    );
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_status(source_status::relink_status_text(&result));
                    });
                    submit_shelf_refresh(&state, &channel, &db_path);
                }
                "rename" => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_shelf_menu_index(-2);
                        guard.open_rename("重命名书架显示名", &title, &id_text);
                    });
                }
                "move" => {
                    // 设计稿 C5「移动到分类（书籍）」：与分类行「…」**调同一浮层**，
                    // 只是标题与说明不同。书籍**没有不可选的目标**（任何分类含未分类都可作目标），
                    // 与分类移动（自身+子孙置灰）不同。
                    let rows = crate::category_ops::book_move_targets(&db_path).unwrap_or_default();
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_shelf_menu_index(-2);
                        let mut dialog = guard.dialog().clone();
                        dialog.kind = DIALOG_KIND_CATEGORY;
                        dialog.category_dialog_error = String::new();
                        dialog.category_dialog_title = format!("移动书籍「{title}」");
                        // C5：说明与分类移动不同 —— 点明「未分类 = 无归属」且根不可作目标。
                        dialog.category_dialog_parent =
                            "选择目标分类（「未分类」= 移出所有分类；「全部书籍」是根，不是分类）"
                                .to_string();
                        dialog.category_dialog_value = String::new();
                        dialog.category_dialog_label = "移动".to_string();
                        dialog.category_dialog_id = String::new();
                        // 分类来源留空；改用 `move_source_book_id` 标记来源是书籍。
                        dialog.category_dialog_parent_id = String::new();
                        dialog.move_source_book_id = book_id.to_string();
                        dialog.category_move_target_index = -1;
                        dialog.category_delete_id = String::new();
                        dialog.category_delete_target_id = String::new();
                        dialog.category_delete_destination = 0;
                        dialog.category_menu_items = rows
                            .iter()
                            .map(|row| ChoiceRowData {
                                name: row.name.clone(),
                                current: row.current,
                                enabled: row.enabled,
                            })
                            .collect();
                        guard.set_dialog(dialog);
                    });
                }
                "remove" => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_shelf_menu_index(-2);
                        guard.open_confirm(
                            "remove",
                            &id_text,
                            "移出书架",
                            &format!("将把《{title}》移出书架；进度与书签会保留。\n原始 TXT 文件不会被修改或删除；再次导入同一文件即可恢复。"),
                            "脚注：若要连同进度与书签一起删除，请在行级菜单选择「彻底删除记录…」。",
                            "同时删除该书的章节索引与分页缓存",
                            "移出书架",
                            true,
                        );
                    });
                }
                "purge" => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_shelf_menu_index(-2);
                        guard.open_confirm(
                            "purge",
                            &id_text,
                            "彻底删除记录",
                            &format!("将删除《{title}》的全部本地记录：来源、章节索引、阅读进度与书签。\n原始 TXT 文件不会被修改或删除。此操作不可撤销。"),
                            "",
                            "",
                            "彻底删除",
                            true,
                        );
                    });
                }
                _ => {}
            }
        }
    });
    ui.on_shelf_relink_all({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let picker = Arc::clone(&picker);
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let ids: Vec<i64> = lock(&state)
                .shelf_rows()
                .iter()
                .filter(|row| row.needs_relink)
                .filter_map(|row| row.id.parse::<i64>().ok())
                .collect();
            if ids.is_empty() {
                set_status_text(&ui, &state, "重新关联", "当前没有待重新关联的条目");
                return;
            }
            let results =
                shelf_ops::relink_all(&db_path, &ids, picker.as_ref(), import::now_unix());
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_status(format!(
                    "重新关联（{} 本）：{}",
                    ids.len(),
                    results.join("；")
                ));
                guard.ignore_shelf_notice();
            });
            submit_shelf_refresh(&state, &channel, &db_path);
        }
    });
    ui.on_shelf_notice_dismiss({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                // 「忽略」只收起通知：状态是持久事实，下次启动仍会提示。
                guard.ignore_shelf_notice();
                guard.set_status("已忽略失效提示（状态仍会保留，下次启动时再次提示）");
            });
        }
    });

    // ---- 分类侧栏回调（V1.1）----
    // 侧栏只上报「点了哪一行 / 要折叠 / 要开菜单」；
    // 选中、折叠与过滤的**判定**都在 Rust（`category_tree`），界面不推断。
    ui.on_shelf_category_select({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let id = id.to_string();
            // 再点已选中的行 → 回到根（设计稿 C1「规则」）。
            let next = {
                let guard = lock(&state);
                if guard.shelf_category() == id {
                    String::new()
                } else {
                    id
                }
            };
            let scope = crate::category_tree::breadcrumb_scope_label(&next);
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_shelf_category(next);
                guard.set_status(format!("分类：{scope}"));
            });
            submit_shelf_refresh(&state, &channel, &db_path);
        }
    });
    ui.on_shelf_category_toggle({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let parsed = id.to_string().parse::<i64>().ok();
            mutate_and_refresh(&ui, &state, |guard| {
                if let Some(category_id) = parsed {
                    guard.toggle_shelf_collapsed(category_id);
                }
            });
            submit_shelf_refresh(&state, &channel, &db_path);
        }
    });
    ui.on_shelf_category_menu({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let id = id.to_string();
            mutate_and_refresh(&ui, &state, |guard| {
                // 再点同一行的「…」关闭菜单（设计稿 C2：同一时刻只展开一个）。
                if guard.category_menu_id() == id {
                    guard.close_category_menu();
                } else {
                    guard.set_category_menu_id(id);
                }
            });
        }
    });
    ui.on_category_menu_close({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.close_category_menu();
            });
        }
    });

    // 分类行内菜单动作 → 打开对应浮层（新建子分类 / 重命名 / 移动 / 删除）。
    ui.on_category_menu_picked({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move |action, id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let action = action.to_string();
            let id = id.to_string();
            let db = db_path.clone();
            let parsed = id.parse::<i64>().ok();

            if action == "category-sync" {
                let Some(category_id) = parsed else {
                    set_status_text(&ui, &state, "同步范围", "分类标识非法");
                    return;
                };
                let mut storage = match reading_storage::Storage::open(&db_path) {
                    Ok(storage) => storage,
                    Err(error) => {
                        set_status_text(&ui, &state, "同步范围", &format!("打开数据库失败：{error}"));
                        return;
                    }
                };
                let mut store = match reading_storage::sync::SyncStore::open(Some(&db_path)) {
                    Ok(store) => store,
                    Err(error) => {
                        set_status_text(&ui, &state, "同步范围", &format!("读取同步状态失败：{error}"));
                        return;
                    }
                };
                let excluded = reading_storage::sync::is_category_excluded(
                    &store,
                    storage.conn(),
                    category_id,
                )
                .unwrap_or(false);
                let result = reading_storage::sync::set_category_excluded(
                    &mut store,
                    storage.conn(),
                    category_id,
                    !excluded,
                )
                .and_then(|_| store.save());
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.close_category_menu();
                    guard.set_status(match result {
                        Ok(()) if !excluded => "已将该分类设为仅本地（子分类一并排除）".to_string(),
                        Ok(()) => "已恢复该分类的同步".to_string(),
                        Err(error) => format!("同步范围设置失败：{error}"),
                    });
                });
                submit_shelf_refresh(&state, &channel, &db_path);
                return;
            }

            // 移动态需要目标列表（自身与子孙不可选；判定在 Rust）。
            let targets = if action == "category-move" {
                parsed.and_then(|cid| crate::category_ops::move_targets(&db, cid).ok())
            } else {
                None
            };
            // 删除态需要书籍计数（分类自身 + 全部子孙）。
            let plan = if action == "category-delete" {
                parsed.and_then(|cid| crate::category_ops::delete_plan(&db, cid).ok())
            } else {
                None
            };
            let current_name = {
                let guard = lock(&state);
                guard
                    .shelf_categories()
                    .iter()
                    .find(|row| row.id == id)
                    .map(|row| row.name.clone())
                    .unwrap_or_default()
            };

            mutate_and_refresh(&ui, &state, |guard| {
                let mut dialog = guard.dialog().clone();
                dialog.kind = DIALOG_KIND_CATEGORY;
                dialog.category_dialog_error = String::new();
                dialog.category_delete_id = id.clone();
                dialog.category_delete_target_id = String::new();
                // 默认**未选**（删除态必须显式选，规格 R3）。
                dialog.category_delete_destination = 0;
                dialog.category_menu_items = Vec::new();
                match action.as_str() {
                    "category-add-child" => {
                        dialog.category_dialog_title = "新建子分类".to_string();
                        dialog.category_dialog_parent =
                            format!("父分类：{current_name}");
                        dialog.category_dialog_value = String::new();
                        dialog.category_dialog_label = "创建".to_string();
                        // 新建子分类：目标是父分类自身（不是删除去向）。
                        dialog.category_delete_id = String::new();
                        dialog.category_dialog_parent_id = id.clone();
                        dialog.category_delete_destination = 0;
                    }
                    "category-rename" => {
                        dialog.category_dialog_title = "重命名分类".to_string();
                        dialog.category_dialog_parent =
                            format!("原名称：{current_name}");
                        dialog.category_dialog_value = current_name.clone();
                        dialog.category_dialog_label = "保存".to_string();
                        dialog.category_delete_id = id.clone();
                    }
                    "category-move" => {
                        dialog.category_dialog_title =
                            format!("移动分类「{current_name}」");
                        dialog.category_dialog_parent = String::new();
                        dialog.category_dialog_value = String::new();
                        dialog.category_dialog_label = "移动".to_string();
                        // ⚠️ 必须**清空** `category_delete_id`：`category_dialog_mode` **先判**它非空
                        // ⇒ 返回 1（删除态）⇒ 浮层渲染成**删除去向列表**而不是分类列表
                        // （实测缺陷：点「移动」弹出的是「移入另一分类…/一并移出书架/移回根」）。
                        // 早前注释写「移动态下 delete_id 不参与判定」是**错的**。
                        // 移动来源已存于 `category_dialog_parent_id`，确认时读的也是它。
                        dialog.category_delete_id = String::new();
                        dialog.category_dialog_parent_id = id.clone();
                        // 单选高亮复位（否则会残留上一次移动的高亮）。
                        dialog.category_move_target_index = -1;
                        dialog.move_source_book_id = String::new();
                    }
                    "category-delete" => {
                        dialog.category_dialog_title =
                            format!("删除分类「{current_name}」");
                        let count = plan
                            .as_ref()
                            .map(|item| item.book_count)
                            .unwrap_or(0);
                        dialog.category_dialog_parent = if count > 0 {
                            format!(
                                "该分类及其下级分类共有 {count} 本书，请选择这些书的去向（未选择时不会执行删除）。原始 TXT 不受影响。"
                            )
                        } else {
                            "该分类下没有书籍，可直接删除。原始 TXT 不受影响。".to_string()
                        };
                        dialog.category_dialog_value = String::new();
                        dialog.category_dialog_label = "删除分类".to_string();
                    }
                    _ => {}
                }
                guard.set_dialog(dialog);
            });

            // 移动态的目标行注入浮层的 `category-target-rows`（投影时消费）。
            if let Some(rows) = targets {
                let choice_rows: Vec<ChoiceRowData> = rows
                    .into_iter()
                    .map(|row| ChoiceRowData {
                        name: row.name,
                        current: false,
                        enabled: row.enabled,
                    })
                    .collect();
                mutate_and_refresh(&ui, &state, |guard| {
                    let mut dialog = guard.dialog().clone();
                    dialog.category_menu_items = choice_rows;
                    guard.set_dialog(dialog);
                });
            }
        }
    });
    // ---- 阅读历史回调（V1.1）----
    // 「打开这本书」：与书架行点击**同一函数**（`open_reader_from_shelf`）。
    ui.on_shelf_history_open({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let reader = Arc::clone(&reader);
        let settings_slot = Arc::clone(&settings_slot);
        let viewport_slot = Arc::clone(&viewport_slot);
        let font_slot = Arc::clone(&font_slot);
        let db_path = db_path.clone();
        move |book_id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            open_reader_from_shelf(
                &ui,
                &state,
                &reader,
                &settings_slot,
                &viewport_slot,
                &font_slot,
                &db_path,
                &book_id,
            );
        }
    });
    // 「最近阅读」入口（V1.1；Q5 裁定：独立菜单项，**不在分类侧栏**）。
    ui.on_shelf_history_toggle({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let entering = {
                let mut guard = lock(&state);
                let entering = !guard.history_mode();
                guard.set_history_mode(entering);
                entering
            };
            if entering {
                // 进入历史：投影一次（失败也进入，但如实回报）。
                refresh_history(&ui, &state, &db_path, None);
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("最近阅读（按打开时间倒序；点行可打开该书）".to_string());
                });
            } else {
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_status("已返回书架".to_string());
                });
            }
        }
    });

    // 「清空历史」：**先弹确认**（设计稿 H3；直接删是数据事故）。
    ui.on_shelf_history_clear({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // 弹窗正文由 **Rust 读回条数**（不接收界面传入数字，避免显示过期值）。
            let body = match crate::history_view::clear_confirm_text(&db_path) {
                Ok(text) => text,
                Err(message) => {
                    set_status_text(&ui, &state, "清空历史", &message);
                    return;
                }
            };
            mutate_and_refresh(&ui, &state, |guard| {
                let mut dialog = guard.dialog().clone();
                dialog.kind = 1;
                dialog.confirm_title = "清空阅读历史".to_string();
                dialog.confirm_body = body.clone();
                dialog.confirm_note = "此操作只删除阅读流水本身。".to_string();
                dialog.confirm_checkbox_label = String::new();
                dialog.confirm_label = "清空历史".to_string();
                dialog.confirm_danger = true;
                dialog.confirm_action = "history-clear".to_string();
                dialog.confirm_book_id = String::new();
                guard.set_dialog(dialog);
            });
        }
    });

    // 「清除这条」/「清除该书的全部流水」。
    ui.on_shelf_history_row_menu({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move |entry_id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let parsed = entry_id.to_string().parse::<i64>();
            let text = match parsed {
                Ok(id) => match clear_history_entry(&db_path, id) {
                    Ok(true) => "已清除该条阅读记录".to_string(),
                    Ok(false) => "该条阅读记录已不存在".to_string(),
                    Err(message) => format!("清除失败：{message}"),
                },
                Err(_) => "阅读记录 id 无法解析".to_string(),
            };
            refresh_history(&ui, &state, &db_path, Some(text));
        }
    });
    ui.on_shelf_history_group_menu({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move |book_id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let parsed = book_id.to_string().parse::<i64>();
            let text = match parsed {
                Ok(id) => clear_history_for_book(&db_path, id),
                Err(_) => "书籍 id 无法解析".to_string(),
            };
            refresh_history(&ui, &state, &db_path, Some(text));
        }
    });
    // 展开 / 收起某本书的流水。
    ui.on_shelf_history_group_toggle({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move |book_id| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let parsed = book_id.to_string().parse::<i64>().ok();
            mutate_and_refresh(&ui, &state, |guard| {
                if let Some(id) = parsed {
                    guard.toggle_history_group(id);
                }
            });
            refresh_history(&ui, &state, &db_path, None);
        }
    });
    // 切换「流水 / 按书聚合」；聚合态下再点一次同一按钮 = 请求清空（走确认弹窗）。
    ui.on_shelf_history_view_set({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move |grouped| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            mutate_and_refresh(&ui, &state, |guard| {
                guard.set_history_grouped(grouped);
            });
            refresh_history(&ui, &state, &db_path, None);
        }
    });

    ui.on_sync_menu({
        let state = Arc::clone(&state);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let sync = lock(&settings_slot).sync().clone();
            if !sync.enabled {
                set_status_text(&ui, &state, "同步", "WebDAV 未启用：当前按离线模式运行");
                return;
            }
            if !sync.is_ready() {
                set_status_text(
                    &ui,
                    &state,
                    "同步",
                    "请先在设置页填写 HTTPS 地址与用户名（密码按需）",
                );
                return;
            }
            mutate_and_refresh(&ui, &state, |guard| guard.open_sync_menu());
        }
    });
    ui.on_shelf_import_batch({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let picker = Arc::clone(&picker);
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // 已记住选择时**直接执行**，不再询问（设计稿 C7「记住开关」）。
            if let Some(remembered) = crate::settings::load_import_organize_choice(&db_path) {
                if let Some(directory) = picker.as_ref().pick_directory().ok().flatten() {
                    open_organize_dialog(&ui, &state, &db_path, vec![directory]);
                    mutate_and_refresh(&ui, &state, |guard| {
                        let mut dialog = guard.dialog().clone();
                        // 记住态：勾选保持勾选，且直接按记住的选项确认。
                        dialog.organize_remember = true;
                        guard.set_dialog(dialog);
                    });
                    execute_organize_import(&ui, &state, &channel, &db_path, remembered);
                    return;
                }
            }
            // 未记住：先选目录（比多选文件更贴近「按目录名归类」的语义）。
            let picked = picker.as_ref().pick_directory();
            let directory = match picked {
                Ok(Some(path)) => path,
                // 用户取消：零改动，不弹归类浮层。
                Ok(None) => return,
                Err(error) => {
                    // 不支持选目录时**如实回报**，并退回多选文件。
                    let fallback = picker.as_ref().pick_txt_files();
                    match fallback {
                        Ok(None) => return,
                        Ok(Some(paths)) => {
                            open_organize_dialog(&ui, &state, &db_path, paths);
                        }
                        Err(second) => {
                            let message = format!(
                                "无法打开批量导入对话框：{}；多选也不可用：{}",
                                error.message(),
                                second.message()
                            );
                            mutate_and_refresh(&ui, &state, |guard| {
                                guard.set_status(message);
                            });
                        }
                    }
                    return;
                }
            };
            open_organize_dialog(&ui, &state, &db_path, vec![directory]);
        }
    });

    // 导入归类浮层：勾选「记住」。
    ui.on_organize_remembered({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |value| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let value = value;
            mutate_and_refresh(&ui, &state, |guard| {
                let mut dialog = guard.dialog().clone();
                dialog.organize_remember = value;
                guard.set_dialog(dialog);
            });
        }
    });

    // 导入归类浮层：两个确认按钮（共用一次执行路径，仅选择不同）。
    ui.on_organize_import_plain({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            execute_organize_import(&ui, &state, &channel, &db_path, false);
        }
    });
    ui.on_organize_import_organized({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            execute_organize_import(&ui, &state, &channel, &db_path, true);
        }
    });

    ui.on_shelf_category_add({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // 新建分类：父分类 = 当前选中（根时为「全部书籍」）。
            let (parent_id, parent_label) = {
                let guard = lock(&state);
                let id = guard.shelf_category().to_string();
                let label = crate::category_tree::breadcrumb_scope_label(&id);
                (id, label)
            };
            let db = db_path.clone();
            mutate_and_refresh(&ui, &state, |guard| {
                let mut dialog = guard.dialog().clone();
                dialog.kind = DIALOG_KIND_CATEGORY;
                dialog.category_dialog_title = "新建分类".to_string();
                dialog.category_dialog_parent = format!(
                    "父分类：{parent_label}（可在分类行「…」中选择「新建子分类」以指定父级）"
                );
                dialog.category_dialog_value = String::new();
                dialog.category_dialog_error = String::new();
                dialog.category_dialog_label = "创建".to_string();
                dialog.category_dialog_id = String::new();
                dialog.category_dialog_parent_id = parent_id;
                // 新建态：去向字段不参与（0 = 未选）。
                dialog.category_delete_destination = 0;
                dialog.category_delete_target_id = String::new();
                dialog.category_menu_items = Vec::new();
                guard.set_dialog(dialog);
            });
            let _ = db;
        }
    });

    // 分类浮层：名称编辑（只更新输入；合法性在确认时由 Rust 判定）。
    ui.on_category_dialog_name_edited({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        move |text| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let text = text.to_string();
            mutate_and_refresh(&ui, &state, |guard| {
                let mut dialog = guard.dialog().clone();
                dialog.category_dialog_value = text;
                // 输入变化时清掉旧错误（同父同名提示不再适用）。
                dialog.category_dialog_error = String::new();
                guard.set_dialog(dialog);
            });
        }
    });

    // 分类浮层：选择目标（删除态=去向；移动态=目标分类）。
    ui.on_category_dialog_target_picked({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let db_path = db_path.clone();
        move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let index = index as i32;
            // 「移入另一分类」需要把第 1 个选项展开为目标选择器：
            // 用同一浮层的移动态承载（目标列表由 Rust 给出，不可选项被禁用）。
            //
            // ⚠️ **必须限定「删除态」**：移动态（mode=2）的 index 0 是**虚拟节点「移到根下」**，
            // 若裸判 `index == 0` 会把它误当「移入另一分类」⇒ 弹出「原分类下的书将移入…」
            // 并切成删除子态，且此后**无法再选中该虚拟节点**（实测缺陷）。
            if index == 0 && category_dialog_mode(&lock(&state).dialog().clone()) == 1 {
                let dialog = lock(&state).dialog().clone();
                // 源分类 id 统一取 `category_dialog_parent_id`（移动态的来源）。
                let source = dialog.category_dialog_parent_id.parse::<i64>().ok();
                let targets =
                    source.and_then(|cid| crate::category_ops::move_targets(&db_path, cid).ok());
                mutate_and_refresh(&ui, &state, |guard| {
                    let mut dialog = guard.dialog().clone();
                    dialog.category_dialog_title = "选择移入的分类".to_string();
                    dialog.category_dialog_parent =
                        "原分类下的书将移入所选分类；原始 TXT 不受影响。".to_string();
                    dialog.category_dialog_label = "移动".to_string();
                    // 记住「从删除态来」，确认时按删除执行。
                    dialog.category_delete_destination = 4;
                    guard.set_dialog(dialog);
                });
                if let Some(rows) = targets {
                    let choice_rows: Vec<ChoiceRowData> = rows
                        .into_iter()
                        .map(|row| ChoiceRowData {
                            name: row.name,
                            current: false,
                            enabled: row.enabled,
                        })
                        .collect();
                    mutate_and_refresh(&ui, &state, |guard| {
                        let mut dialog = guard.dialog().clone();
                        dialog.category_menu_items = choice_rows;
                        guard.set_dialog(dialog);
                    });
                }
                return;
            }
            mutate_and_refresh(&ui, &state, |guard| {
                let mut dialog = guard.dialog().clone();
                // 界面给的是 0 基下标；`category_delete_destination` 口径为 1 基（0=未选）。
                // 移动态（mode=2）：下标对应 `move_target_ids`，写回目标 id。
                if category_dialog_mode(&dialog) == 2 {
                    let picked = index.max(0) as usize;
                    // 来源是**书籍**（C5）：目标来自 `book_move_target_ids`（任何分类都可选）；
                    // 来源是**分类**：目标来自 `move_target_ids`（自身与子孙已在核心置灰）。
                    let rows = if dialog.move_source_book_id.is_empty() {
                        dialog
                            .category_dialog_parent_id
                            .parse::<i64>()
                            .ok()
                            .and_then(|source_id| {
                                crate::category_ops::move_target_ids(&db_path, source_id).ok()
                            })
                    } else {
                        crate::category_ops::book_move_target_ids(&db_path).ok()
                    };
                    // 目标清单取不到时**不写目标**（保持「未选」），不得默认取根。
                    if let Some(rows) = rows {
                        match rows.get(picked).copied() {
                            // 真实分类：写 id。
                            Some(Some(target)) => {
                                dialog.category_delete_target_id = target.to_string();
                                dialog.category_delete_destination = 1;
                                // 单选高亮下标（移动态专用；不能用 destination 推导）。
                                dialog.category_move_target_index = picked as i32;
                            }
                            // 「未分类」：目标 id 留**空串** ⇒ 确认时 `parse()` 失败得到 `None`
                            // ⇒ `move_book(.., None)` 正是「移出所有分类」的口径。
                            Some(None) => {
                                dialog.category_delete_target_id = String::new();
                                dialog.category_delete_destination = 1;
                                dialog.category_move_target_index = picked as i32;
                            }
                            None => {}
                        }
                    }
                } else {
                    dialog.category_delete_destination = (index + 1).max(0);
                }
                guard.set_dialog(dialog);
            });
        }
    });

    // 分类浮层：确认执行（新建 / 重命名 / 删除 / 移动）。
    ui.on_category_dialog_confirm({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let snapshot_dialog = lock(&state).dialog().clone();
            let db = db_path.clone();
            let outcome: Result<String, String> = (|| {
                let target_id = snapshot_dialog
                    .category_delete_target_id
                    .parse::<i64>()
                    .ok();
                let source_id = snapshot_dialog
                    .category_delete_id
                    .parse::<i64>()
                    .unwrap_or(-1);
                // 形态由 `category_dialog_mode` 判定（Rust 侧唯一口径）。
                match category_dialog_mode(&snapshot_dialog) {
                    0 => {
                        // 名称态：目标 id 为空 = 根下新建；非空 = 在该分类下新建。
                        if snapshot_dialog.category_dialog_id.is_empty() {
                            crate::category_ops::create_category(
                                &db,
                                target_id,
                                snapshot_dialog.category_dialog_value.trim(),
                            )
                        } else {
                            crate::category_ops::rename_category(
                                &db,
                                source_id,
                                snapshot_dialog.category_dialog_value.trim(),
                            )
                        }
                    }
                    1 => crate::category_ops::delete_category(
                        &db,
                        source_id,
                        crate::category_ops::DeleteChoice::from_index(
                            snapshot_dialog.category_delete_destination,
                            target_id.unwrap_or(0),
                        ),
                    ),
                    2 => {
                        if !snapshot_dialog.move_source_book_id.is_empty() {
                            // **书籍**移动（C5）：`None` = 未分类（移出所有分类）。
                            let book_id = snapshot_dialog
                                .move_source_book_id
                                .parse::<i64>()
                                .unwrap_or(-1);
                            crate::category_ops::move_book(&db, book_id, target_id)
                        } else {
                            // 移动态的源分类 id 统一取 `category_dialog_parent_id`。
                            let move_source = snapshot_dialog
                                .category_dialog_parent_id
                                .parse::<i64>()
                                .unwrap_or(-1);
                            crate::category_ops::move_category(&db, move_source, target_id)
                        }
                    }
                    _ => Err("未识别的操作".to_string()),
                }
            })();

            match outcome {
                Ok(text) => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.close_dialog();
                        guard.set_status(text);
                    });
                    submit_shelf_refresh(&state, &channel, &db_path);
                }
                Err(message) => {
                    // 失败**保留弹窗**并显示错误（如同父同名、未选去向），
                    // 不得静默关闭让用户以为成功。
                    mutate_and_refresh(&ui, &state, |guard| {
                        let mut dialog = guard.dialog().clone();
                        dialog.category_dialog_error = message;
                        guard.set_dialog(dialog);
                    });
                }
            }
        }
    });
    ui.on_dialog_confirm({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move |checked| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let dialog = lock(&state).dialog().clone();
            match dialog.confirm_action.as_str() {
                // V1.1：清空全部阅读流水（设计稿 H3）。
                // 「取消」不发写请求（`dialog-cancel` 只关弹窗），确认后**只删流水**。
                "history-clear" => {
                    let cleared = match clear_history(&db_path) {
                        Ok(count) => count,
                        Err(message) => {
                            set_status_text(&ui, &state, "清空历史", &message);
                            return;
                        }
                    };
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.close_dialog();
                    });
                    refresh_history(
                        &ui,
                        &state,
                        &db_path,
                        Some(format!(
                            "已清空 {cleared} 条阅读流水（书籍、进度与书签未改动）"
                        )),
                    );
                }
                "remove" => {
                    let Ok(book_id) = dialog.confirm_book_id.parse::<i64>() else {
                        return;
                    };
                    match shelf_ops::remove_book(&db_path, book_id, checked, import::now_unix()) {
                        Ok(text) => {
                            mutate_and_refresh(&ui, &state, |guard| {
                                guard.close_dialog();
                                guard.set_status(text.clone());
                            });
                            show_toast(
                                &ui,
                                &state,
                                "已移出书架（记录与进度保留）",
                                "去书架",
                                "shelf",
                            );
                        }
                        Err(error) => set_status_text(&ui, &state, "移出书架", &error.to_string()),
                    }
                    submit_shelf_refresh(&state, &channel, &db_path);
                }
                "purge" => {
                    let Ok(book_id) = dialog.confirm_book_id.parse::<i64>() else {
                        return;
                    };
                    match shelf_ops::purge_book(&db_path, book_id) {
                        Ok(text) => {
                            mutate_and_refresh(&ui, &state, |guard| {
                                guard.close_dialog();
                                guard.set_status(text.clone());
                            });
                            show_toast(&ui, &state, "已彻底删除记录（原始 TXT 未动）", "", "");
                        }
                        Err(error) => set_status_text(&ui, &state, "彻底删除", &error.to_string()),
                    }
                    submit_shelf_refresh(&state, &channel, &db_path);
                }
                "clear-index" => match shelf_ops::clear_index(&db_path) {
                    Ok(report) => {
                        let text = shelf_ops::IndexClearPreview::result_text(&report);
                        mutate_and_refresh(&ui, &state, |guard| {
                            guard.close_dialog();
                            guard.set_status(text.clone());
                        });
                        show_toast(&ui, &state, text.clone(), "", "");
                        submit_shelf_refresh(&state, &channel, &db_path);
                    }
                    Err(error) => set_status_text(&ui, &state, "清理索引", &error.to_string()),
                },
                _ => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.close_dialog();
                    });
                }
            }
        }
    });
    ui.on_webdav_config_test({
        let weak = ui.as_weak();
        move |_enabled, url, user, password| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let url = url.as_str().trim().to_string();
            let user = user.as_str().trim().to_string();
            if !url.starts_with("https://") || user.is_empty() {
                ui.set_webdav_test_status("请先填写 https:// 地址与用户名".into());
                return;
            }
            let config = crate::webdav::WebDavConfig {
                base_url: url,
                username: user,
                password: password.to_string(),
            };
            let message = match crate::webdav::WebDavClient::new(&config)
                .and_then(|client| client.check_connection())
            {
                Ok(()) => "连接成功：地址与认证有效".to_string(),
                Err(error) => error,
            };
            ui.set_webdav_test_status(message.into());
        }
    });
    ui.on_webdav_config_cancelled({
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_webdav_dialog_open(false);
            }
        }
    });
    ui.on_webdav_config_saved({
        let state = Arc::clone(&state);
        let settings_slot = Arc::clone(&settings_slot);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move |enabled, url, user, password, remote_progress| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let url = url.as_str().trim().to_string();
            let user = user.as_str().trim().to_string();
            let warning = if enabled && !url.starts_with("https://") {
                "；地址不是 HTTPS，同步会失败"
            } else if enabled && user.is_empty() {
                "；用户名为空，同步会失败"
            } else {
                ""
            };
            let config = crate::sync_config::SyncConfig {
                enabled,
                base_url: url,
                username: user,
                password: password.to_string(),
                progress: if remote_progress {
                    settings::PROGRESS_REMOTE_IF_NEWER.to_string()
                } else {
                    settings::PROGRESS_KEEP_LOCAL.to_string()
                },
            };
            {
                let mut guard = lock(&settings_slot);
                guard.set_sync_config(config);
                if let Err(error) = settings::save(&db_path, &guard, import::now_unix()) {
                    drop(guard);
                    set_status_text(&ui, &state, "WebDAV 配置", &format!("保存失败：{error}"));
                    return;
                }
            }
            ui.set_webdav_dialog_open(false);
            if let Ok(fresh) = settings::load(&db_path) {
                *lock(&settings_slot) = fresh;
            }
            set_status_text(
                &ui,
                &state,
                "WebDAV 配置",
                &if enabled {
                    format!("已保存并启用{warning}")
                } else {
                    "已保存；WebDAV 未启用，按离线模式运行".to_string()
                },
            );
        }
    });
    ui.on_dialog_rename_save({
        let state = Arc::clone(&state);
        let weak = ui.as_weak();
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        move |name| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let dialog = lock(&state).dialog().clone();
            match shelf_ops::rename_book(
                &db_path,
                dialog.rename_book_id.parse().unwrap_or(-1),
                name.as_str(),
                import::now_unix(),
            ) {
                Ok(text) => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.close_dialog();
                        guard.set_status(text.clone());
                    });
                    show_toast(&ui, &state, "已重命名", "", "");
                    submit_shelf_refresh(&state, &channel, &db_path);
                }
                Err(error) => set_status_text(&ui, &state, "重命名", &error.to_string()),
            }
        }
    });

    // ---- 程序化验证：启动期驱动（走与界面回调同一批函数）----
    if let Some(result) = import::startup_import(&db_path) {
        mutate_and_refresh(&ui, &state, |guard| {
            guard.set_status(match &result {
                Ok(report) => format!("启动期导入（程序化验证）：{}", report.status_text()),
                Err(error) => format!(
                    "启动期导入失败（{}）：{}",
                    error.kind.code(),
                    error.message()
                ),
            });
        });
    }
    if let Some(result) = source_status::startup_relink(&db_path) {
        mutate_and_refresh(&ui, &state, |guard| {
            guard.set_status(format!(
                "启动期重新关联（程序化验证）：{}",
                source_status::relink_status_text(&result)
            ));
        });
    }

    let request = lock(&state).next_shelf_request(db_path.clone());
    if !channel.submit(request) {
        bridge.project_now();
    }

    // ---- 窗口映射完成后取真实尺寸、完成首屏分页并跑启动期驱动 ----
    slint::Timer::single_shot(Duration::from_millis(STARTUP_ALIGN_MS), {
        let state = Arc::clone(&state);
        let reader = Arc::clone(&reader);
        let tracker = Arc::clone(&tracker);
        let settings_slot = Arc::clone(&settings_slot);
        let viewport_slot = Arc::clone(&viewport_slot);
        let font_slot = Arc::clone(&font_slot);
        let channel = Arc::clone(&channel);
        let db_path = db_path.clone();
        let weak = ui.as_weak();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            // 以**当前真实窗口尺寸**为准：槽位里可能仍是窗口管理器套用首选尺寸
            // 之前的瞬时尺寸（曾导致首屏 NR-PAGE 记为 560×400）。
            let size = ui.window().size();
            let scale = ui.window().scale_factor().max(1.0);
            let mut viewport = MappedViewport::new(
                (size.width as f32 / scale).round() as u32,
                (size.height as f32 / scale).round() as u32,
            )
            .with_scale_milli((scale * 1_000.0).round() as u32);
            if !viewport.is_usable() {
                viewport = *lock(&viewport_slot);
            }
            let measured = PlatformFontMetrics::from_px(
                ui.get_body_ascent().max(0.0).round() as u32,
                ui.get_body_descent().max(0.0).round() as u32,
            );
            let font = if measured.is_known() {
                measured
            } else {
                *lock(&font_slot)
            };
            let loaded = lock(&settings_slot).clone();

            // 0) 书架视图/排序/搜索驱动（与界面同一入口）。
            if let Some(view) = env_text(SHELF_VIEW_ENV) {
                let value = if view == "cards" { 1 } else { 0 };
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_shelf_view(value);
                });
            }
            if let Some(sort) = env_text(SHELF_SORT_ENV) {
                let value = match sort.as_str() {
                    "title" => app_state::SORT_TITLE,
                    "imported" => app_state::SORT_IMPORTED,
                    _ => app_state::SORT_RECENT,
                };
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_shelf_sort(value);
                });
            }
            if let Some(search) = env_text(SHELF_SEARCH_ENV) {
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_shelf_search(search);
                });
            }
            if let Some(index) = env_i64(SHELF_MENU_ENV) {
                mutate_and_refresh(&ui, &state, |guard| {
                    guard.set_shelf_menu_index(index as i32);
                });
            }
            if let Some(action) = env_text(SHELF_ACTION_ENV) {
                if let Some((kind, id)) = action.split_once(':') {
                    ui.invoke_shelf_row_action(kind.into(), id.into());
                }
            }

            // ---- 浮层交互驱动（**必须放在阅读器早退之前**）----
            // ⚠️ 本启动块在 `reader_selection_from_env()` 为 `None` 时会 **提前 return**
            // （书架场景即如此）⇒ 放在该 return 之后的驱动**永不执行**。
            // 实测教训：两个驱动原先放在尾部，书架场景下浮层「选目标 / 确认」从未触发。
            if let Some(id) = env_text(CATEGORY_MOVE_DIALOG_ENV) {
                ui.invoke_category_menu_picked("category-move".into(), id.into());
            }
            if let Some(index) = env_i64(DIALOG_TARGET_ENV) {
                // 与界面 `target-picked(index)` **同一回调**（对等性纪律）。
                ui.invoke_category_dialog_target_picked(index as i32);
            }
            // ⚠️ **顺序**：选目标必须**先于**确认。此前写成「确认在前、选目标在后」
            // ⇒ 确认时还没有目标 ⇒ 书籍被移到「未分类」（端到端实测 category_id 仍为 NULL）。
            if env_flag(CATEGORY_DIALOG_CONFIRM_ENV) {
                // 与界面浮层「确认」按钮**同一回调**（对等性纪律）。
                ui.invoke_category_dialog_confirm();
            }
            if env_flag(SHORTCUTS_ENV) {
                ui.invoke_shortcuts_toggle();
            }
            if env_flag(CLEAR_INDEX_ENV) {
                ui.invoke_settings_clear_index();
            }

            // ---- V1.1 分类驱动（与界面回调**同一入口**）----
            // 目的：门禁只跑驱动时，界面入口缺失不会被发现；故每个界面入口
            // 都配一个等价驱动，且驱动**调用同一回调**（不是复制一份逻辑）。
            if let Some(id) = env_text(SHELF_OPEN_CATEGORY_ENV) {
                ui.invoke_shelf_category_select(id.into());
            }
            // 导入驱动**必须在分类选择之后**（否则导入时作用域仍是「全部书籍」）。
            if env_flag(SHELF_IMPORT_ENV) {
                ui.invoke_shelf_import();
            }
            if let Some(spec) = env_text(CATEGORY_ADD_ENV) {
                // `父id:名称`；无冒号 = 当前选中分类下。
                let (parent, name) = match spec.split_once(':') {
                    Some((parent, name)) => (parent.trim().parse::<i64>().ok(), name.trim()),
                    None => (None, spec.trim()),
                };
                let parent = if name.is_empty() { None } else { parent };
                drive_category(
                    &ui,
                    &state,
                    &channel,
                    &db_path,
                    CategoryDrive::Create {
                        parent,
                        name: name.to_string(),
                    },
                );
            }
            if let Some(spec) = env_text(CATEGORY_RENAME_ENV) {
                if let Some((id, name)) = spec.split_once(':') {
                    if let Ok(parsed) = id.trim().parse::<i64>() {
                        drive_category(
                            &ui,
                            &state,
                            &channel,
                            &db_path,
                            CategoryDrive::Rename {
                                id: parsed,
                                name: name.trim().to_string(),
                            },
                        );
                    }
                }
            }
            if let Some(spec) = env_text(CATEGORY_MOVE_ENV) {
                if let Some((id, target)) = spec.split_once(':') {
                    if let Ok(parsed) = id.trim().parse::<i64>() {
                        drive_category(
                            &ui,
                            &state,
                            &channel,
                            &db_path,
                            CategoryDrive::Move {
                                id: parsed,
                                target: target.trim().parse::<i64>().ok(),
                            },
                        );
                    }
                }
            }
            if let Some(spec) = env_text(CATEGORY_DELETE_ENV) {
                if let Some((id, destination)) = spec.split_once(':') {
                    if let Ok(parsed) = id.trim().parse::<i64>() {
                        // 缺省（空 / 非法）= **未选去向** → 必须被拒（规格 R3）。
                        let choice = match destination.trim() {
                            "root" => crate::category_ops::DeleteChoice::MoveToRoot,
                            "remove" => crate::category_ops::DeleteChoice::RemoveFromShelf,
                            other => other
                                .strip_prefix("other:")
                                .and_then(|value| value.trim().parse::<i64>().ok())
                                .map(crate::category_ops::DeleteChoice::MoveToCategory)
                                .unwrap_or(crate::category_ops::DeleteChoice::None),
                        };
                        drive_category(
                            &ui,
                            &state,
                            &channel,
                            &db_path,
                            CategoryDrive::Delete { id: parsed, choice },
                        );
                    }
                }
            }
            if let Some(spec) = env_text(BOOK_MOVE_ENV) {
                if let Some((book, category)) = spec.split_once(':') {
                    if let Ok(parsed) = book.trim().parse::<i64>() {
                        let outcome = crate::category_ops::move_book(
                            &db_path,
                            parsed,
                            category.trim().parse::<i64>().ok(),
                        );
                        let text = match outcome {
                            Ok(message) => message,
                            Err(message) => format!("移动书籍失败：{message}"),
                        };
                        mutate_and_refresh(&ui, &state, |guard| {
                            guard.set_status(text.clone());
                        });
                        submit_shelf_refresh(&state, &channel, &db_path);
                    }
                }
            }
            // 背景图驱动：与界面设置页**同一写入路径**
            // （`background_ops::install` / `clear`），不复制逻辑。
            if env_flag(BACKGROUND_CLEAR_ENV) {
                match crate::background_ops::clear(&db_path, import::now_unix()) {
                    Ok(()) => log_line("NR-BG cleared=1"),
                    Err(message) => log_line(&format!("NR-BG cleared=0 detail={message}")),
                }
                if let Ok(fresh) = settings::load(&db_path) {
                    *lock(&settings_slot) = fresh;
                }
                refresh_background_ui(&ui, &state, &db_path);
            }
            if let Some(spec) = env_text(BACKGROUND_SET_ENV) {
                // 解析 `<源路径>[:fit][:scrim]`（Windows 盘符含冒号，故从右往左取）。
                let mut parts: Vec<&str> = spec.rsplitn(3, ':').collect();
                let source = parts.pop().unwrap_or_default();
                let fit = parts.pop().and_then(|token| match token {
                    "cover" => Some(reading_storage::background::FitMode::Cover),
                    "tile" => Some(reading_storage::background::FitMode::Tile),
                    "center" => Some(reading_storage::background::FitMode::Center),
                    _ => None,
                });
                let scrim = parts.pop().and_then(|token| token.parse::<i64>().ok());
                match crate::background_ops::install(
                    &db_path,
                    Path::new(source),
                    fit,
                    scrim,
                    import::now_unix(),
                ) {
                    Ok(view) => log_line(&format!(
                        "NR-BG installed=1 scrim={} fit={} alpha={}",
                        view.scrim_permille,
                        view.fit_mode.as_i64(),
                        view.scrim_alpha
                    )),
                    Err(message) => log_line(&format!("NR-BG installed=0 detail={message}")),
                }
                if let Ok(fresh) = settings::load(&db_path) {
                    *lock(&settings_slot) = fresh;
                }
                refresh_background_ui(&ui, &state, &db_path);
            }

            // 自定义配色驱动：与界面设置页**同一写入路径**
            // （`write_theme_base` / `write_theme_enabled`），不复制逻辑。
            if let Some(spec) = env_text(THEME_SET_ENV) {
                for item in spec.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some((raw_key, raw_value)) = item.split_once('=') {
                        let field = raw_key.trim();
                        let value = raw_value.trim();
                        let outcome = if field == "on" {
                            write_theme_enabled(&db_path, value == "1" || value == "true")
                        } else {
                            let key = match field {
                                "fg" => settings::KEY_BASE_FOREGROUND,
                                "bg" => settings::KEY_BASE_BACKGROUND,
                                "primary" => settings::KEY_BASE_PRIMARY,
                                "accent" => settings::KEY_BASE_ACCENT,
                                other => {
                                    log_line(&format!(
                                        "NR-THEME field=0 detail=unknown key={other}"
                                    ));
                                    continue;
                                }
                            };
                            write_theme_base(&db_path, key, value)
                        };
                        match outcome {
                            Ok(()) => {
                                log_line(&format!("NR-THEME field=1 key={field} value={value}"))
                            }
                            Err(message) => {
                                log_line(&format!("NR-THEME field=0 key={field} detail={message}"))
                            }
                        }
                    }
                }
                // 重载设置并重新注入（与界面改完基色后的路径一致）。
                if let Ok(fresh) = settings::load(&db_path) {
                    *lock(&settings_slot) = fresh;
                }
                let dark = lock(&settings_slot).theme_dark();
                match apply_custom_theme(&ui, &db_path, dark) {
                    Ok(Some(report)) => log_line(&format!(
                        "NR-THEME applied=1 contrast={} passes={}",
                        report.label(),
                        report.passes
                    )),
                    Ok(None) => log_line("NR-THEME applied=1 custom=0"),
                    Err(message) => log_line(&format!("NR-THEME applied=0 detail={message}")),
                }
            }

            // 阅读历史驱动：与界面按钮**同一回调**（Q5：独立菜单项，不在侧栏）。
            if let Some(value) = env_text(HISTORY_VIEW_ENV) {
                let want_history = !matches!(value.as_str(), "0" | "off" | "shelf");
                let current = lock(&state).history_mode();
                if want_history != current {
                    ui.invoke_shelf_history_toggle();
                }
            }
            if env_flag(HISTORY_CLEAR_ENV) {
                // 与界面「清空历史」**同一回调**：它内部弹确认，此处再点一次确认。
                ui.invoke_shelf_history_clear();
                ui.invoke_dialog_confirm(false);
            }

            // 批量导入归类驱动：走**与界面按钮相同**的两个函数
            // （`open_organize_dialog` → `execute_organize_import`）。
            if let Some(spec) = env_text(IMPORT_ORGANIZE_ENV) {
                // 解析 `<目录>[:yes|no][:remember]`（Windows 路径含盘符冒号，
                // 故只按**最后两段**判定，不在前段切）。
                let mut parts: Vec<&str> = spec.split(':').collect();
                let mut remember = false;
                if parts.last() == Some(&"remember") {
                    remember = true;
                    parts.pop();
                }
                let organized = !parts.last().is_some_and(|last| *last == "no");
                if parts
                    .last()
                    .is_some_and(|last| matches!(*last, "yes" | "no"))
                {
                    parts.pop();
                }
                let directory = parts.join(":");
                if !directory.is_empty() {
                    open_organize_dialog(&ui, &state, &db_path, vec![PathBuf::from(&directory)]);
                    if remember {
                        mutate_and_refresh(&ui, &state, |guard| {
                            let mut dialog = guard.dialog().clone();
                            dialog.organize_remember = true;
                            guard.set_dialog(dialog);
                        });
                    }
                    // 驱动**直接确认**（界面路径需要用户点按钮）。
                    execute_organize_import(&ui, &state, &channel, &db_path, organized);
                }
            }

            // 0a) 书架「阅读」入口（与整行点击**同一函数**）。
            if let Some(target) = env_text(SHELF_OPEN_ENV) {
                open_reader_from_shelf(
                    &ui,
                    &state,
                    &reader,
                    &settings_slot,
                    &viewport_slot,
                    &font_slot,
                    &db_path,
                    &target,
                );
            }
            let Some(selection) = reader_selection_from_env() else {
                return;
            };
            // 注意：`lock(&state)` 的临时 guard 会活到语句结束，绝不能出现在参数位置
            // （否则 open_reader 内投影时会对同一把锁再次加锁 → 自锁死）。
            let toolbar_open_now = lock(&state).project().reader.toolbar_open;
            let Some(mut session) = open_reader(
                &ui,
                &state,
                &db_path,
                viewport,
                font,
                toolbar_open_now,
                &loaded,
                &selection,
            ) else {
                return;
            };
            // 全局设置（按文本设置并持久化）。
            if let Some(pairs) = env_text(SETTINGS_SET_ENV) {
                match parse_setting_pairs(&pairs) {
                    Ok(pairs) => {
                        apply_settings_value(
                            &ui,
                            &state,
                            &db_path,
                            &settings_slot,
                            Some(&mut session),
                            &pairs
                                .first()
                                .map(|(key, _)| key.clone())
                                .unwrap_or_default(),
                            SettingsChange::Pairs(pairs),
                        );
                    }
                    Err(error) => set_status_text(&ui, &state, "设置", &error),
                }
            }
            // 章节跳转。
            if let Some(sequence) = env_i64(CHAPTER_JUMP_ENV) {
                if let Err(error) = jump_to_chapter(
                    &ui,
                    &state,
                    &db_path,
                    &mut session,
                    &tracker,
                    sequence.clamp(0, i64::from(u32::MAX)) as u32,
                ) {
                    set_status_text(&ui, &state, "章节跳转", &error.message());
                }
            }
            // 手动覆盖内容编码（选项弹窗「应用」的等价入口）。
            if let Some(name) = env_text(ENCODING_SELECT_ENV) {
                let encoding = crate::pagination::parse_encoding(&name);
                apply_encoding_override(&ui, &state, &db_path, &mut session, &tracker, encoding);
            }
            // 沉浸阅读（界面「沉浸阅读」按钮的等价入口）。
            if env_flag(IMMERSIVE_ENV) {
                apply_immersive(&ui, &state, &db_path, &mut session, &tracker, true);
            }
            // 沉浸态顶部悬停（浮出工具条）。
            if let Some(hover) = env_text(IMMERSIVE_HOVER_ENV) {
                ui.invoke_reader_zone_hover(hover == "1");
            }
            // 用户入口翻页（含进度保存）。
            if let Some(turns) = env_i64(UI_TURNS_ENV) {
                let _ = user_turns(
                    &ui,
                    &state,
                    &db_path,
                    &mut session,
                    &tracker,
                    turns.clamp(-10_000, 10_000) as i32,
                    "翻页",
                );
            }
            // 书签：新增 → 跳转 → 重命名 → 删除（走行内两段确认入口）。
            if let Some(title) = env_text(MARK_ADD_ENV) {
                add_mark_at_current(&ui, &state, &db_path, &session, Some(&title));
            }
            if let Some(id) = env_i64(MARK_JUMP_ENV) {
                jump_to_mark(&ui, &state, &db_path, &mut session, &tracker, id);
            }
            if let Some(spec) = env_text(MARK_RENAME_ENV) {
                if let Some((id, title)) = spec.split_once(':') {
                    if let Ok(id) = id.trim().parse::<i64>() {
                        rename_selected_mark(&ui, &state, &db_path, &session, id, title.trim());
                    }
                }
            }
            if let Some(id) = env_i64(MARK_DELETE_ENV) {
                let id = id.to_string();
                ui.invoke_mark_delete(id.clone().into());
                ui.invoke_mark_delete_confirm(id.into());
            }
            // 面板投影（目录 / 书签窗口）。
            match env_text(PANEL_ENV).as_deref() {
                Some("toc") => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.set_toc_open(true);
                    });
                    project_toc(&ui, &state, &session, None);
                }
                Some("marks") => {
                    mutate_and_refresh(&ui, &state, |guard| {
                        guard.toggle_marks_panel();
                    });
                    project_marks(&ui, &state, &db_path, &session, None);
                }
                _ => {}
            }
            if let Some(text) = env_text(PANEL_SEARCH_ENV) {
                let mode = env_text(PANEL_ENV);
                if mode.as_deref() == Some("marks") {
                    ui.invoke_mark_search_edited(text.clone().into());
                } else {
                    ui.invoke_toc_search_edited(text.into());
                }
            }
            // 进度条跳转（与界面进度条同一回调）。
            if let Some(ratio) = env_f64(PROGRESS_SEEK_ENV) {
                ui.invoke_reader_progress_seek(ratio as f32);
            }
            // 显式保存进度。
            if env_flag(SAVE_PROGRESS_ENV) {
                save_current(&ui, &state, &db_path, &session, &tracker, "保存进度");
            }
            // 字号变化（直接分页，不经过用户入口）。
            if let Some(font_px) = env_i64(READER_FONT_ENV) {
                match session
                    .runtime
                    .set_font_size_px(font_px.clamp(1, 400) as u32)
                {
                    Ok(result) => {
                        project_reader_outcome(&ui, &state, &session, &result.outcome, "字号变化")
                    }
                    Err(error) => set_status_text(&ui, &state, "字号变化", &error.message()),
                }
            }
            if let Some(turns) = env_i64(READER_TURNS_ENV) {
                let outcome = session
                    .runtime
                    .turn_pages(turns.clamp(-10_000, 10_000) as i32);
                project_reader_outcome(&ui, &state, &session, &outcome, "翻页");
                project_toc(&ui, &state, &session, None);
            }
            {
                let mut slot = lock(&reader);
                *slot = Some(session);
            }
            // 目录滚轮 / 滚动条：直接调用 Slint 侧回调（与用户操作**同一条路径**）。
            if let Some(delta) = env_f64(TOC_WHEEL_ENV) {
                ui.invoke_toc_wheel(delta as f32);
            }
            if let Some(ratio) = env_f64(TOC_SEEK_ENV) {
                ui.invoke_toc_seek((ratio as f32) * 1000.0, 1000.0);
            }
            if let Some(sequence) = env_i64(TOC_JUMP_ENV) {
                let text: slint::SharedString = sequence.to_string().into();
                ui.invoke_chapter_jump(text);
            }
            // 弹窗确认 / 取消（与界面弹窗按钮同一回调）。
            if let Some(value) = env_text(DIALOG_CONFIRM_ENV) {
                ui.invoke_dialog_confirm(value == "1");
            }
            if env_flag(DIALOG_CANCEL_ENV) {
                ui.invoke_dialog_cancel();
            }
            // 输入入口程序化验证（投递真实窗口事件）。
            let events = dispatch_input_events(
                &ui,
                &state,
                &db_path,
                &reader,
                &tracker,
                env_text(KEY_EVENTS_ENV).as_deref(),
                env_text(WHEEL_EVENTS_ENV).as_deref(),
            );
            if events > 0 {
                log_line(&format!(
                    "NR-INPUT-DONE events={events} text_focus={}",
                    u8::from(env_flag(TEXT_FOCUS_ENV))
                ));
            }
            let _ = &channel;
        }
    });

    if let Some(ms) = exit_after_ms_from_env() {
        slint::Timer::single_shot(Duration::from_millis(ms), || {
            let _ = slint::quit_event_loop();
        });
    }

    let result = ui.run();

    // 退出前保存「最近一次变化后的位置」（用户入口已保存过时这里是幂等空写）。
    if let Some(session) = lock(&reader).as_ref() {
        let dirty = lock(&tracker).is_dirty();
        if dirty {
            save_current(&ui, &state, &db_path, session, &tracker, "退出");
        }
    }

    // 退出清理：先释放 UI（回调随组件释放），再关闭后台通道，避免残留进程。
    drop(ui);
    drop(channel);
    let _ = worker.join();

    result
}
