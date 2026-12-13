//! What is the same on every computer: the pages of Windows' settings, and a few commands.

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Lock,
    Sleep,
    Restart,
    ShutDown,
    SignOut,
    EmptyBin,
    Files,
    Usage,
    Changes,
    Tasks,
    Quit,
}

impl Command {
    /// Whether it ends what someone is doing, so that Enter has to be pressed twice.
    pub fn asks(self) -> bool {
        matches!(self, Command::Restart | Command::ShutDown | Command::SignOut)
    }
}

/// Title, other words for it, what it does, and a symbol in Segoe MDL2 Assets.
pub const COMMANDS: &[(&str, &str, Command, char)] = &[
    ("Lock", "lock screen computer", Command::Lock, '\u{E72E}'),
    ("Sleep", "suspend standby", Command::Sleep, '\u{E708}'),
    ("Restart", "reboot", Command::Restart, '\u{E777}'),
    ("Shut Down", "power off shutdown turn off", Command::ShutDown, '\u{E7E8}'),
    ("Sign Out", "log off logout", Command::SignOut, '\u{F3B1}'),
    ("Empty Recycle Bin", "trash", Command::EmptyBin, '\u{E74D}'),
    ("Disk Usage", "space full issai", Command::Usage, '\u{E9F9}'),
    ("What Changed", "disk space history full issai", Command::Changes, '\u{E81C}'),
    ("Task Manager", "issai processes cpu memory", Command::Tasks, '\u{E9D9}'),
    ("File Browser", "issai explorer folders", Command::Files, '\u{E8B7}'),
    ("Quit issai", "exit close", Command::Quit, '\u{E8BB}'),
];

/// Title, other words for it, and where it is.
pub const SETTINGS: &[(&str, &str, &str)] = &[
    ("Bluetooth & Devices", "headphones pair", "bluetooth"),
    ("Display", "monitor resolution screen scale hdr", "display"),
    ("Night Light", "blue", "nightlight"),
    ("Sound", "volume audio speakers microphone output", "sound"),
    ("App Volume", "mixer audio", "apps-volume"),
    ("Notifications", "alerts", "notifications"),
    ("Focus Assist", "do not disturb quiet hours", "quiethours"),
    ("Power & Sleep", "battery screen timeout", "powersleep"),
    ("Storage", "disk space cleanup", "storagesense"),
    ("Multitasking", "snap alt tab desktops", "multitasking"),
    ("Projecting to This PC", "miracast", "project"),
    ("Remote Desktop", "rdp", "remotedesktop"),
    ("Clipboard", "history paste", "clipboard"),
    ("About This PC", "version specs name system", "about"),
    ("Printers & Scanners", "print", "printers"),
    ("Mouse", "pointer cursor wheel", "mousetouchpad"),
    ("Touchpad", "gestures", "devices-touchpad"),
    ("Typing", "autocorrect keyboard", "typing"),
    ("AutoPlay", "usb", "autoplay"),
    ("Network Status", "internet ethernet ip", "network-status"),
    ("Wi-Fi", "wifi wireless internet", "network-wifi"),
    ("Ethernet", "network lan ip", "network-ethernet"),
    ("VPN", "network", "network-vpn"),
    ("Airplane Mode", "flight", "network-airplanemode"),
    ("Mobile Hotspot", "tethering share internet", "network-mobilehotspot"),
    ("Proxy", "network", "network-proxy"),
    ("Background", "wallpaper desktop picture", "personalization-background"),
    ("Colors", "dark mode light theme accent", "colors"),
    ("Lock Screen", "picture", "lockscreen"),
    ("Themes", "personalization cursor icons", "themes"),
    ("Fonts", "typeface", "fonts"),
    ("Start Menu", "personalization", "personalization-start"),
    ("Taskbar", "personalization icons", "taskbar"),
    ("Installed Apps", "uninstall programs remove features", "appsfeatures"),
    ("Default Apps", "browser open with", "defaultapps"),
    ("Optional Features", "windows openssh", "optionalfeatures"),
    ("Startup Apps", "boot autostart", "startupapps"),
    ("Your Info", "account picture", "yourinfo"),
    ("Sign-in Options", "password pin fingerprint hello", "signinoptions"),
    ("Other Users", "family accounts", "otherusers"),
    ("Date & Time", "clock timezone", "dateandtime"),
    ("Region", "country format", "regionformatting"),
    ("Language", "keyboard layout", "regionlanguage"),
    ("Game Mode", "gaming", "gaming-gamemode"),
    ("Game Bar", "xbox gaming record", "gaming-gamebar"),
    ("Graphics", "gpu performance hardware acceleration", "display-advancedgraphics"),
    ("Magnifier", "zoom accessibility", "easeofaccess-magnifier"),
    ("Text Size", "bigger accessibility display", "easeofaccess-display"),
    ("Narrator", "screen reader accessibility", "easeofaccess-narrator"),
    ("Privacy", "permissions tracking", "privacy"),
    ("Camera Privacy", "webcam permissions", "privacy-webcam"),
    ("Microphone Privacy", "permissions", "privacy-microphone"),
    ("Windows Update", "updates version", "windowsupdate"),
    ("Windows Security", "defender antivirus virus", "windowsdefender"),
    ("Troubleshoot", "fix problems", "troubleshoot"),
    ("Recovery", "reset restore", "recovery"),
    ("Activation", "license key", "activation"),
    ("For Developers", "developer mode", "developers"),
];
