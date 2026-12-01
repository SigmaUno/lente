use gpui_kit::assets::icon_assets;

icon_assets!(pub LenteIcons, [
    ALargeSmall,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    Asterisk,
    Ban,
    BatteryCharging,
    BatteryFull,
    BatteryLow,
    BatteryMedium,
    BatteryWarning,
    Battery,
    Bell,
    BookOpen,
    Bot,
    Building2,
    Calendar,
    CaseSensitive,
    ChartPie,
    Check,
    ChevronDown,
    ChevronLeft,
    ChevronRight,
    ChevronUp,
    ChevronsUpDown,
    CircleAlert,
    CircleCheck,
    CircleUser,
    CircleX,
    Close,
    Copy,
    Cpu,
    Dash,
    Delete,
    EllipsisVertical,
    Ellipsis,
    ExternalLink,
    EyeOff,
    Eye,
    FileText,
    File,
    FolderClosed,
    FolderOpen,
    Folder,
    Frame,
    GalleryVerticalEnd,
    Globe,
    HardDrive,
    HeartOff,
    Heart,
    Inbox,
    Info,
    Inspector,
    LayoutDashboard,
    LoaderCircle,
    Loader,
    Map,
    Maximize,
    MemoryStick,
    Menu,
    Mic,
    Minimize,
    Minus,
    Moon,
    Network,
    Palette,
    PanelBottomOpen,
    PanelBottom,
    PanelLeftClose,
    PanelLeftOpen,
    PanelLeft,
    PanelRightClose,
    PanelRightOpen,
    PanelRight,
    Pause,
    Play,
    Plus,
    Redo2,
    Redo,
    RefreshCw,
    Replace,
    RotateCw,
    Search,
    Settings2,
    Settings,
    SortAscending,
    SortDescending,
    SquareTerminal,
    Square,
    StarFill,
    StarOff,
    Star,
    Sun,
    ThumbsDown,
    ThumbsUp,
    TriangleAlert,
    Undo2,
    Undo,
    User,
]);

#[cfg(test)]
mod tests {
    use super::LenteIcons;
    use gpui_kit::{AssetSource, assets::Assets};

    #[test]
    fn ships_the_reviewed_component_icons() {
        let excluded = [
            "icons/github.svg",
            "icons/resize-corner.svg",
            "icons/window-close.svg",
            "icons/window-maximize.svg",
            "icons/window-minimize.svg",
            "icons/window-restore.svg",
        ];
        let mut expected: Vec<_> = Assets::iter()
            .filter(|path| !excluded.contains(&path.as_ref()))
            .collect();
        expected.sort_unstable();
        let mut selected = LenteIcons.list("icons/").unwrap();
        selected.sort_unstable();
        assert_eq!(selected.len(), expected.len());
        for (path, default) in selected.iter().zip(expected) {
            assert_eq!(path.as_ref(), default.as_ref());
            let svg = LenteIcons.load(path).unwrap().unwrap();
            assert_eq!(svg, Assets::get(path).unwrap().data);
        }
        for path in excluded {
            assert!(LenteIcons.load(path).unwrap().is_none());
        }
    }
}
