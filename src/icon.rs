//! 图标与中文字体。
//!
//! 图标沿用 0.1.0 编译期嵌入的官方黑色鲸鱼 RGBA（16/32/256 三档同源），
//! 直接喂给 egui，不再需要 HICON / CreateIcon 那套 Win32 位图构造。
//!
//! 中文字体**不内嵌**（微软雅黑 19 MB / Noto Sans SC 17 MB，会让安装包体积
//! 翻十倍）：改为运行期从系统字体加载，找不到时优雅降级为 egui 默认字体
//! （中文会显示为方块，但不影响程序运行）。
//!
//! 字体发现策略（只用 std，不加任何依赖）：
//!  - Linux 等 fontconfig 环境：先用 `fc-list :lang=zh-cn` 取「确实覆盖简体中文」
//!    的（文件, 面下标）集合，再用 `fc-match` 按偏好解析；只有命中集合的结果才采用
//!    —— fc-match 在找不到家族时也会回退到任意字体，不核对就会选到没有中文的字体。
//!    同时把 fc-match 给出的面下标传进 egui，TTC 合集才会取到正确的那一面。
//!  - fc-list / fc-match 不可用（精简系统、容器等）：回退到常见发行版的固定
//!    Noto / 文泉驿 / 文鼎 / Droid 路径；TTC 自带 `name` 表解析，优先挑简体中文面。
//!  - Windows：系统字体目录（%WINDIR%\Fonts）+ 用户字体目录
//!    （%LOCALAPPDATA%\Microsoft\Windows\Fonts），微软雅黑优先，再 Noto、等线、
//!    黑体、宋体等候选。
//!  - macOS：系统自带的苹方 / 冬青黑 / Arial Unicode。
//!
//! 所有外部命令失败、路径不存在、文件头不对都静默跳过，最后降级为 egui 默认字体。

use std::sync::OnceLock;

/// 任务栏 / 窗口图标（256×256 高清鲸鱼）。
pub const TASKBAR_ICON_RGBA: &[u8] = include_bytes!("icon-256.rgba");
pub const TASKBAR_ICON_SIZE: u32 = 256;

/// 侧栏 / 标题使用的 32×32 鲸鱼（黑色）。
pub const LOGO_RGBA: &[u8] = include_bytes!("icon-32.rgba");
pub const LOGO_SIZE: u32 = 32;

/// 供 eframe 设置窗口图标。
pub fn window_icon() -> egui::IconData {
    egui::IconData {
        rgba: TASKBAR_ICON_RGBA.to_vec(),
        width: TASKBAR_ICON_SIZE,
        height: TASKBAR_ICON_SIZE,
    }
}

/// 顶栏使用高清源，按 4×4 覆盖率预滤波到 64px。托盘仍使用原 32px 资产。
/// `dark = true` 时用白色版本，保证深色顶栏上也看得清。
pub fn logo_texture(ctx: &egui::Context, dark: bool) -> egui::TextureHandle {
    static LIGHT: OnceLock<egui::TextureHandle> = OnceLock::new();
    static DARK: OnceLock<egui::TextureHandle> = OnceLock::new();
    let (cell, name) = if dark {
        (&DARK, "dsh-whale-white")
    } else {
        (&LIGHT, "dsh-whale")
    };
    cell.get_or_init(|| {
        let mut rgba = vec![if dark { 255 } else { 0 }; 64 * 64 * 4];
        for y in 0..64 {
            for x in 0..64 {
                let mut alpha = 0_u16;
                for dy in 0..4 {
                    for dx in 0..4 {
                        alpha += TASKBAR_ICON_RGBA[((4 * y + dy) * 256 + 4 * x + dx) * 4 + 3] as u16;
                    }
                }
                rgba[(y * 64 + x) * 4 + 3] = ((alpha + 8) / 16) as u8;
            }
        }
        let img = egui::ColorImage::from_rgba_unmultiplied([64, 64], &rgba);
        ctx.load_texture(name, img, egui::TextureOptions::LINEAR)
    })
    .clone()
}

/// 候选字体：文件路径 + 文件内的面下标（TTC 合集才需要）。
///
/// `index` 为 `Some` 时直接用（fontconfig 解析结果、Windows 已知常规面）；
/// 为 `None` 时在加载时解析 TTC 的 `name` 表，优先挑「简体中文」那一面
/// （普通 ttf/otf 或无匹配时解析结果就是 0）。
struct FontCandidate {
    path: std::path::PathBuf,
    index: Option<u32>,
}

/// 去重加入候选（同文件同面只保留第一次出现的位置，即最高优先级）。
fn push_unique(candidates: &mut Vec<FontCandidate>, candidate: FontCandidate) {
    if candidates
        .iter()
        .any(|existing| existing.path == candidate.path && existing.index == candidate.index)
    {
        return;
    }
    candidates.push(candidate);
}

// ── Windows：系统字体目录 + 用户字体目录 ─────────────────────────────────────

#[cfg(windows)]
fn cjk_font_candidates() -> Vec<FontCandidate> {
    // 系统字体目录按环境变量定位，不写死盘符；再补默认值与用户字体目录
    //（Win10 1809+ 允许把字体装到 %LOCALAPPDATA%\Microsoft\Windows\Fonts）。
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for key in ["WINDIR", "SystemRoot"] {
        if let Some(root) = std::env::var_os(key) {
            dirs.push(std::path::PathBuf::from(root).join("Fonts"));
        }
    }
    dirs.push(std::path::PathBuf::from(r"C:\Windows\Fonts"));
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(
            std::path::PathBuf::from(local)
                .join("Microsoft")
                .join("Windows")
                .join("Fonts"),
        );
    }
    // 路径按小写去重（Windows 大小写不敏感；WINDIR 与 SystemRoot 常常只是大小写不同）。
    let mut seen: Vec<String> = Vec::new();
    dirs.retain(|dir| {
        let key = dir.to_string_lossy().to_lowercase();
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });

    // 文件名候选按观感排序；.ttc 的已知常规面直接用下标 0，
    // 只有 Noto CJK 合集需要按名称表挑简体中文面。
    const FILES: [(&str, Option<u32>); 11] = [
        ("msyh.ttc", Some(0)),             // 微软雅黑（常规）
        ("msyh.ttf", Some(0)),             // 旧版 Windows 的单文件雅黑
        ("NotoSansSC-VF.ttf", Some(0)),    // Noto Sans SC（可变字体，系统/用户目录都可能）
        ("NotoSansSC-Regular.otf", Some(0)),
        ("NotoSansCJK-Regular.ttc", None), // Noto CJK 合集：挑简体中文面
        ("Deng.ttf", Some(0)),             // 等线
        ("simhei.ttf", Some(0)),           // 黑体
        ("simsun.ttc", Some(0)),           // 宋体
        ("msyhl.ttc", Some(0)),            // 雅黑 Light（兜底）
        ("msyhbd.ttc", Some(0)),           // 雅黑 Bold（兜底）
        ("Dengb.ttf", Some(0)),            // 等线 Bold（兜底）
    ];

    let mut out = Vec::new();
    for (file, index) in FILES {
        for dir in &dirs {
            push_unique(
                &mut out,
                FontCandidate {
                    path: dir.join(file),
                    index,
                },
            );
        }
    }
    out
}

// ── Linux 等 fontconfig 环境 ─────────────────────────────────────────────────

#[cfg(all(unix, not(target_os = "macos")))]
fn cjk_font_candidates() -> Vec<FontCandidate> {
    // 偏好顺序：无衬线简体中文优先，再文泉驿、衬线、明体兜底。
    const FAMILIES: [&str; 8] = [
        "Noto Sans CJK SC",
        "Noto Sans SC",
        "Source Han Sans SC",
        "WenQuanYi Micro Hei",
        "WenQuanYi Zen Hei",
        "Noto Serif CJK SC",
        "AR PL UMing CN",
        "Droid Sans Fallback",
    ];
    // fc-list / fc-match 不可用（精简容器、Flatpak 等）时的固定路径兜底，
    // 覆盖 Debian/Ubuntu、Fedora、Arch、Alpine 等常见安装目录。
    const FALLBACK_FILES: [&str; 15] = [
        "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSansCJKsc-Regular.otf",
        "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/google-noto-cjk/NotoSansCJK-VF.otf.ttc",
        "/usr/share/fonts/noto/NotoSansCJK-Regular.ttc",
        "/usr/share/fonts/opentype/noto/NotoSerifCJK-Regular.ttc",
        "/usr/share/fonts/truetype/noto/NotoSansSC-Regular.ttf",
        "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        "/usr/share/fonts/truetype/arphic/uming.ttc",
        "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        "/usr/share/fonts/opentype/source-han-sans/SourceHanSansSC-Regular.otf",
        "/usr/share/fonts/adobe-source-han-sans/SourceHanSansSC-Regular.otf",
    ];

    let mut out = Vec::new();

    // 1) fontconfig：只采用「:lang=zh-cn 覆盖集合」里的（文件, 面）。
    if let Some(faces) = fontconfig_cjk_faces() {
        let capable: std::collections::HashSet<(std::path::PathBuf, u32)> = faces
            .into_iter()
            .map(|(file, index)| (canonical_path(&file), index))
            .collect();
        for family in FAMILIES {
            let Some((file, index)) = fontconfig_match(family) else {
                continue;
            };
            if capable.contains(&(canonical_path(&file), index)) {
                push_unique(
                    &mut out,
                    FontCandidate {
                        path: file,
                        index: Some(index),
                    },
                );
            }
        }
    }

    // 2) 固定路径兜底：面下标在加载时按 TTC 名称表解析。
    for file in FALLBACK_FILES {
        push_unique(
            &mut out,
            FontCandidate {
                path: std::path::PathBuf::from(file),
                index: None,
            },
        );
    }
    out
}

/// 路径规范化，用于比较 fc-list 与 fc-match 给出的同一个字体文件。
#[cfg(all(unix, not(target_os = "macos")))]
fn canonical_path(path: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// 返回 fontconfig 认为「覆盖简体中文」的（文件, 面下标）列表。
/// `None` 表示 fc-list 不可用或执行失败——此时无法核对字形覆盖，只能走固定路径兜底。
#[cfg(all(unix, not(target_os = "macos")))]
fn fontconfig_cjk_faces() -> Option<Vec<(std::path::PathBuf, u32)>> {
    // 选项放 pattern 前面：musl 的 getopt 不重排参数，放后面会解析失败。
    let output = std::process::Command::new("fc-list")
        .args(["-f", "%{file}\t%{index}\n", ":lang=zh-cn"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut faces = Vec::new();
    for line in text.lines() {
        let mut parts = line.split('\t');
        let Some(file) = parts.next().map(str::trim).filter(|file| !file.is_empty()) else {
            continue;
        };
        let index = parts
            .next()
            .map(str::trim)
            .and_then(|index| index.parse::<u32>().ok())
            .unwrap_or(0);
        faces.push((std::path::PathBuf::from(file), index));
    }
    Some(faces)
}

/// 用 fontconfig 按家族名解析一个字体面；返回（文件, 面下标）。
#[cfg(all(unix, not(target_os = "macos")))]
fn fontconfig_match(family: &str) -> Option<(std::path::PathBuf, u32)> {
    // 带上 :lang=zh-cn，让 fontconfig 优先给出覆盖中文的那一面。
    let pattern = format!("{family}:lang=zh-cn");
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{file}\t%{index}", pattern.as_str()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut parts = text.trim().split('\t');
    let file = parts.next().map(str::trim).unwrap_or("");
    if file.is_empty() {
        return None;
    }
    let index = parts
        .next()
        .and_then(|index| index.trim().parse::<u32>().ok())
        .unwrap_or(0);
    Some((std::path::PathBuf::from(file), index))
}

// ── macOS ────────────────────────────────────────────────────────────────────

#[cfg(target_os = "macos")]
fn cjk_font_candidates() -> Vec<FontCandidate> {
    [
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/Library/Fonts/Arial Unicode.ttf",
    ]
    .iter()
    .map(|file| FontCandidate {
        path: std::path::PathBuf::from(*file),
        index: None,
    })
    .collect()
}

// ── 字体文件 / TTC 解析（纯 std，不引入字体库）────────────────────────────────

/// 最低限度的文件头校验：挡住空文件、HTML 错误页等，避免 egui 解析字体时 panic。
fn looks_like_font(bytes: &[u8]) -> bool {
    let Some(head) = bytes.get(0..4) else {
        return false;
    };
    matches!(
        head,
        [0x00, 0x01, 0x00, 0x00]      // TrueType（sfnt 1.0）
            | [b'O', b'T', b'T', b'O'] // OpenType CFF/CFF2
            | [b't', b'r', b'u', b'e'] // 旧式 TrueType
            | [b't', b't', b'c', b'f'] // TrueType Collection
    )
}

fn read_be_u16(bytes: &[u8], at: usize) -> Option<u16> {
    let end = at.checked_add(2)?;
    let raw = bytes.get(at..end)?;
    Some(u16::from_be_bytes([raw[0], raw[1]]))
}

fn read_be_u32(bytes: &[u8], at: usize) -> Option<u32> {
    let end = at.checked_add(4)?;
    let raw = bytes.get(at..end)?;
    Some(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

/// 读出一个 face 的 `name` 表里的家族名 / 全名（nameID 1、4、16）。
///
/// 只认 UTF-16BE 编码的名称（platform 0 的 Unicode BMP、platform 3 的 Windows BMP），
/// 其余编码直接跳过，避免把 MacRoman 之类的字节流当字符串用。
fn face_family_names(bytes: &[u8], face: usize) -> Vec<String> {
    let mut names = Vec::new();
    let Some(table_count) = read_be_u16(bytes, face.wrapping_add(4)) else {
        return names;
    };

    // sfnt 目录：face+12 起每 16 字节一条表记录（tag、checksum、offset、length）。
    let mut name_table: Option<(usize, usize)> = None;
    for index in 0..usize::from(table_count) {
        let record = face.wrapping_add(12).wrapping_add(index.wrapping_mul(16));
        let Some(tag) = read_be_u32(bytes, record) else {
            break;
        };
        if tag != 0x6E61_6D65 {
            // "name"
            continue;
        }
        let (Some(offset), Some(length)) = (
            read_be_u32(bytes, record.wrapping_add(8)),
            read_be_u32(bytes, record.wrapping_add(12)),
        ) else {
            break;
        };
        name_table = Some((offset as usize, length as usize));
        break;
    }

    let Some((table_offset, table_length)) = name_table else {
        return names;
    };
    let end = table_offset
        .saturating_add(table_length)
        .min(bytes.len());
    if table_offset >= end {
        return names;
    }
    let table = &bytes[table_offset..end];
    let (Some(count), Some(string_offset)) = (read_be_u16(table, 2), read_be_u16(table, 4)) else {
        return names;
    };

    for index in 0..usize::from(count).min(512) {
        let record = 6 + index * 12;
        let (Some(platform), Some(encoding), Some(name_id)) = (
            read_be_u16(table, record),
            read_be_u16(table, record + 2),
            read_be_u16(table, record + 6),
        ) else {
            break;
        };
        if name_id != 1 && name_id != 4 && name_id != 16 {
            continue;
        }
        if !((platform == 0 && encoding <= 3) || (platform == 3 && encoding == 1)) {
            continue;
        }
        let (Some(length), Some(offset)) =
            (read_be_u16(table, record + 8), read_be_u16(table, record + 10))
        else {
            break;
        };
        let start = usize::from(string_offset).saturating_add(usize::from(offset));
        let string_end = start.saturating_add(usize::from(length));
        let Some(raw) = table.get(start..string_end) else {
            continue;
        };
        let units: Vec<u16> = raw
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        if units.is_empty() {
            continue;
        }
        names.push(String::from_utf16_lossy(&units));
    }
    names
}

/// 家族名是否指向「简体中文」那一面（用来在 TTC 合集里挑 face）。
fn is_simplified_chinese_face(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("mono") {
        return false;
    }
    [" sc", " gb", " cn", "simplified", "hans"]
        .iter()
        .any(|hint| lower.contains(*hint))
}

/// 在 TTC 合集里挑简体中文面；不是 TTC、解析失败或找不到时返回 0。
fn ttc_face_index(bytes: &[u8]) -> u32 {
    if !bytes.starts_with(b"ttcf") {
        return 0;
    }
    let Some(count) = read_be_u32(bytes, 8) else {
        return 0;
    };
    let count = (count as usize).min(64);
    for index in 0..count {
        let Some(offset) = read_be_u32(bytes, 12 + index * 4) else {
            return 0;
        };
        let names = face_family_names(bytes, offset as usize);
        if names.iter().any(|name| is_simplified_chinese_face(name)) {
            return index as u32;
        }
    }
    0
}

// ── 安装到 egui ──────────────────────────────────────────────────────────────

/// 安装中文字体到 egui。返回实际加载的字体路径（用于日志/诊断）。
pub fn install_cjk_font(ctx: &egui::Context) -> Option<String> {
    for candidate in cjk_font_candidates() {
        let Ok(bytes) = std::fs::read(&candidate.path) else {
            continue;
        };
        if !looks_like_font(&bytes) {
            continue;
        }
        // TTC 合集没有现成面下标时，按名称表挑简体中文面。
        let index = candidate.index.unwrap_or_else(|| ttc_face_index(&bytes));
        let mut fonts = egui::FontDefinitions::default();
        let mut font = egui::FontData::from_owned(bytes);
        font.index = index;
        fonts
            .font_data
            .insert("cjk".to_owned(), std::sync::Arc::new(font));
        // 插到最前：中文用系统字体，其余字符回落到 egui 默认字体。
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "cjk".to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push("cjk".to_owned());
        ctx.set_fonts(fonts);
        return Some(candidate.path.display().to_string());
    }
    None
}
