use gpui_kit::{KeyBinding, Menu, MenuItem};

gpui_kit::actions!(
    cablepilot,
    [
        RefreshWorkspace,
        OpenCommandPalette,
        QuitApp,
        CloseWorkspaceTab,
        NextWorkspaceTab,
        PreviousWorkspaceTab,
        ToggleSidebar,
    ]
);

pub fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("f5", RefreshWorkspace, None),
        KeyBinding::new("ctrl-k", OpenCommandPalette, None),
        KeyBinding::new("ctrl-w", CloseWorkspaceTab, None),
        KeyBinding::new("ctrl-tab", NextWorkspaceTab, None),
        KeyBinding::new("ctrl-shift-tab", PreviousWorkspaceTab, None),
        KeyBinding::new("ctrl-b", ToggleSidebar, None),
    ]
}

pub fn menus() -> Vec<Menu> {
    vec![
        Menu::new("文件").items([
            MenuItem::action("搜索功能…", OpenCommandPalette),
            MenuItem::action("刷新数据", RefreshWorkspace),
            MenuItem::separator(),
            MenuItem::action("退出", QuitApp),
        ]),
        Menu::new("视图").items([
            MenuItem::action("显示或隐藏导航栏", ToggleSidebar),
            MenuItem::separator(),
            MenuItem::action("下一个工作标签", NextWorkspaceTab),
            MenuItem::action("上一个工作标签", PreviousWorkspaceTab),
            MenuItem::action("关闭工作标签", CloseWorkspaceTab),
        ]),
    ]
}
