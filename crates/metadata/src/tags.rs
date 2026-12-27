//! Canonical EXIF / XMP / IPTC / File / Composite tag catalog.
//!
//! Designed as a single static source of truth shared between the UI editor
//! (grouped into `未定义` / `已有标签` with `常用项` / `所有项` filtering and
//! bilingual search) and future C-ABI bindings.

use albumen_model::ImageFormat;

use crate::validate::is_safe_editable_user_comment;

/// Bitmask of container formats backed by [`ImageFormat`].
///
/// Representation is a single byte so it crosses a C ABI unchanged.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FormatMask(pub u8);

impl FormatMask {
    /// No formats enabled.
    pub const NONE: Self = Self(0);
    /// JPEG container (`FF D8`).
    pub const JPEG: Self = Self(1 << 0);
    /// PNG container (`\x89PNG\r\n\x1a\n`).
    pub const PNG: Self = Self(1 << 1);
    /// WebP RIFF container.
    pub const WEBP: Self = Self(1 << 2);
    /// GIF container (read-only in v1).
    pub const GIF: Self = Self(1 << 3);
    /// HEIF/HEIC container (read-only in v1 per ADR 0009).
    pub const HEIF: Self = Self(1 << 4);
    /// AVIF container (read-only in v1 per ADR 0009).
    pub const AVIF: Self = Self(1 << 5);

    /// Formats supporting direct in-file metadata write-back in v1 (ADR 0009).
    pub const V1_WRITABLE: Self = Self(Self::JPEG.0 | Self::PNG.0 | Self::WEBP.0);

    /// Maps an [`ImageFormat`] to its single-bit [`FormatMask`].
    pub const fn from_image_format(format: ImageFormat) -> Self {
        match format {
            ImageFormat::Jpeg => Self::JPEG,
            ImageFormat::Png => Self::PNG,
            ImageFormat::WebP => Self::WEBP,
            ImageFormat::Gif => Self::GIF,
            ImageFormat::Heif => Self::HEIF,
            ImageFormat::Avif => Self::AVIF,
            ImageFormat::Unknown => Self::NONE,
        }
    }

    /// Returns `true` if `self` includes `format`.
    pub const fn supports(self, format: ImageFormat) -> bool {
        self.intersects(Self::from_image_format(format))
    }

    /// Returns `true` if `self` and `other` share at least one bit.
    pub const fn intersects(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    /// Returns the raw bitmask value.
    pub const fn bits(self) -> u8 {
        self.0
    }
}

/// High-level write capability of a container format in v1 (ADR 0009).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FormatWritability {
    /// Direct atomic in-file write-back supported in v1.
    InPlaceReadWrite = 0,
    /// File bytes stay read-only in v1; edits go to `library.db` or XMP sidecar.
    ReadOnlySidecarOrDb = 1,
    /// Format unrecognized or unsupported for editing.
    ReadOnlyUnsupported = 2,
}

/// Classifies write capability for `format` per ADR 0009.
pub const fn format_writability(format: ImageFormat) -> FormatWritability {
    match format {
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP => {
            FormatWritability::InPlaceReadWrite
        }
        ImageFormat::Heif | ImageFormat::Avif | ImageFormat::Gif => {
            FormatWritability::ReadOnlySidecarOrDb
        }
        ImageFormat::Unknown => FormatWritability::ReadOnlyUnsupported,
    }
}

/// Supported UI localization identifiers for catalog labels and placeholders.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagLocale {
    ZhCn = 0,
    En = 1,
}

/// Logical section grouping in the metadata inspector.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagCategory {
    DateTime = 0,
    Camera = 1,
    Lens = 2,
    Exposure = 3,
    Color = 4,
    Image = 5,
    Location = 6,
    Description = 7,
    Organization = 8,
    Container = 9,
    Composite = 10,
}

impl TagCategory {
    /// Returns the localized category heading.
    pub const fn label(self, locale: TagLocale) -> &'static str {
        match (self, locale) {
            (Self::DateTime, TagLocale::ZhCn) => "日期与时间",
            (Self::DateTime, TagLocale::En) => "Date & Time",
            (Self::Camera, TagLocale::ZhCn) => "相机",
            (Self::Camera, TagLocale::En) => "Camera",
            (Self::Lens, TagLocale::ZhCn) => "镜头",
            (Self::Lens, TagLocale::En) => "Lens",
            (Self::Exposure, TagLocale::ZhCn) => "曝光",
            (Self::Exposure, TagLocale::En) => "Exposure",
            (Self::Color, TagLocale::ZhCn) => "色彩与白平衡",
            (Self::Color, TagLocale::En) => "Color & White Balance",
            (Self::Image, TagLocale::ZhCn) => "图像",
            (Self::Image, TagLocale::En) => "Image",
            (Self::Location, TagLocale::ZhCn) => "位置",
            (Self::Location, TagLocale::En) => "Location",
            (Self::Description, TagLocale::ZhCn) => "描述与版权",
            (Self::Description, TagLocale::En) => "Description & Rights",
            (Self::Organization, TagLocale::ZhCn) => "整理与评分",
            (Self::Organization, TagLocale::En) => "Organization & Rating",
            (Self::Container, TagLocale::ZhCn) => "文件与容器",
            (Self::Container, TagLocale::En) => "File & Container",
            (Self::Composite, TagLocale::ZhCn) => "计算字段",
            (Self::Composite, TagLocale::En) => "Composite",
        }
    }
}

/// Wire/editor value representation of a metadata tag.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValueKind {
    Text = 0,
    Rational = 1,
    U16 = 2,
    U32 = 3,
    I32 = 4,
    F64 = 5,
    DateTime = 6,
    Offset = 7,
    Enum = 8,
    StringList = 9,
    GpsCoord = 10,
}

/// Intrinsic editability classification of a tag.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Editability {
    /// Editable when the container format permits writing (or in DB/sidecar).
    ReadWrite = 0,
    /// Derived or calculated value; editing is always disallowed.
    ReadOnlyDerived = 1,
    /// Container/structural encoding property; editing is always disallowed.
    ReadOnlyContainer = 2,
}

/// Effective edit state combining intrinsic editability, container format,
/// and current payload safety (for example large/JSON `UserComment`).
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TagEditState {
    ReadWriteInPlace = 0,
    ReadWriteSidecarOnly = 1,
    ReadOnlyDerived = 2,
    ReadOnlyContainer = 3,
    ReadOnlyUnsafePayload = 4,
    ReadOnlyUnsupportedFormat = 5,
}

/// Named numeric choice for [`ValueKind::Enum`] tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EnumOption {
    pub value: i32,
    pub zh_label: &'static str,
    pub en_label: &'static str,
}

/// Static definition of a single canonical metadata tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagDef {
    pub id: &'static str,
    pub ifd_path: &'static str,
    pub english_name: &'static str,
    pub zh_label: &'static str,
    pub en_label: &'static str,
    pub category: TagCategory,
    pub is_common: bool,
    pub value_kind: ValueKind,
    pub editability: Editability,
    pub placeholder_zh: &'static str,
    pub placeholder_en: &'static str,
    pub writable_formats: FormatMask,
    pub exif_tag_id: Option<u16>,
    pub enum_options: &'static [EnumOption],
}

impl TagDef {
    /// Returns the localized display label.
    pub const fn label(&self, locale: TagLocale) -> &'static str {
        match locale {
            TagLocale::ZhCn => self.zh_label,
            TagLocale::En => self.en_label,
        }
    }

    /// Returns the localized input placeholder.
    pub const fn placeholder(&self, locale: TagLocale) -> &'static str {
        match locale {
            TagLocale::ZhCn => self.placeholder_zh,
            TagLocale::En => self.placeholder_en,
        }
    }

    /// Returns `true` when this tag supports direct in-file writes for `format`.
    pub const fn can_write_in_place(&self, format: ImageFormat) -> bool {
        matches!(self.editability, Editability::ReadWrite) && self.writable_formats.supports(format)
    }
}

/// Borrowed `(tag_id, value)` pair supplied by callers when searching or partitioning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TagValue<'a> {
    pub tag_id: &'a str,
    pub value: &'a str,
}

/// A catalog tag paired with its currently populated value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DefinedTag<'a> {
    pub tag: &'static TagDef,
    pub value: &'a str,
}

/// Split view matching the `已有标签` (`defined`) and `未定义` (`undefined`) panels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagPartition<'a> {
    pub defined: Vec<DefinedTag<'a>>,
    pub undefined: Vec<&'static TagDef>,
}

/// Computes the effective edit state for `tag` on a file of `format`.
pub fn tag_edit_state(
    tag: &TagDef,
    format: ImageFormat,
    current_value: Option<&str>,
) -> TagEditState {
    match tag.editability {
        Editability::ReadOnlyDerived => return TagEditState::ReadOnlyDerived,
        Editability::ReadOnlyContainer => return TagEditState::ReadOnlyContainer,
        Editability::ReadWrite => {}
    }

    if tag.id == "exif.user_comment"
        && let Some(val) = current_value
        && !val.trim().is_empty()
        && !is_safe_editable_user_comment(val)
    {
        return TagEditState::ReadOnlyUnsafePayload;
    }

    if tag.writable_formats.supports(format) {
        return TagEditState::ReadWriteInPlace;
    }

    match format_writability(format) {
        FormatWritability::ReadOnlySidecarOrDb => TagEditState::ReadWriteSidecarOnly,
        FormatWritability::InPlaceReadWrite | FormatWritability::ReadOnlyUnsupported => {
            TagEditState::ReadOnlyUnsupportedFormat
        }
    }
}

const NO_OPTIONS: &[EnumOption] = &[];

const ORIENTATION_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 1,
        zh_label: "正常（0°）",
        en_label: "Horizontal (normal)",
    },
    EnumOption {
        value: 2,
        zh_label: "水平翻转",
        en_label: "Mirror horizontal",
    },
    EnumOption {
        value: 3,
        zh_label: "旋转 180°",
        en_label: "Rotate 180",
    },
    EnumOption {
        value: 4,
        zh_label: "垂直翻转",
        en_label: "Mirror vertical",
    },
    EnumOption {
        value: 5,
        zh_label: "水平翻转并顺时针 270°",
        en_label: "Mirror horizontal and rotate 270 CW",
    },
    EnumOption {
        value: 6,
        zh_label: "顺时针旋转 90°",
        en_label: "Rotate 90 CW",
    },
    EnumOption {
        value: 7,
        zh_label: "水平翻转并顺时针 90°",
        en_label: "Mirror horizontal and rotate 90 CW",
    },
    EnumOption {
        value: 8,
        zh_label: "顺时针旋转 270°",
        en_label: "Rotate 270 CW",
    },
];

const COLOR_SPACE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 1,
        zh_label: "sRGB",
        en_label: "sRGB",
    },
    EnumOption {
        value: 2,
        zh_label: "Adobe RGB",
        en_label: "Adobe RGB",
    },
    EnumOption {
        value: 0xFFFF,
        zh_label: "未校准",
        en_label: "Uncalibrated",
    },
];

const WHITE_BALANCE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "自动",
        en_label: "Auto",
    },
    EnumOption {
        value: 1,
        zh_label: "手动",
        en_label: "Manual",
    },
];

const EXPOSURE_PROGRAM_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "未定义",
        en_label: "Not Defined",
    },
    EnumOption {
        value: 1,
        zh_label: "手动 (M)",
        en_label: "Manual",
    },
    EnumOption {
        value: 2,
        zh_label: "程序自动 (P)",
        en_label: "Program AE",
    },
    EnumOption {
        value: 3,
        zh_label: "光圈优先 (A/Av)",
        en_label: "Aperture-priority AE",
    },
    EnumOption {
        value: 4,
        zh_label: "快门优先 (S/Tv)",
        en_label: "Shutter speed priority AE",
    },
    EnumOption {
        value: 5,
        zh_label: "创意慢速",
        en_label: "Creative (Slow speed)",
    },
    EnumOption {
        value: 6,
        zh_label: "运动高速",
        en_label: "Action (High speed)",
    },
    EnumOption {
        value: 7,
        zh_label: "人像",
        en_label: "Portrait",
    },
    EnumOption {
        value: 8,
        zh_label: "风景",
        en_label: "Landscape",
    },
];

const EXPOSURE_MODE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "自动",
        en_label: "Auto",
    },
    EnumOption {
        value: 1,
        zh_label: "手动",
        en_label: "Manual",
    },
    EnumOption {
        value: 2,
        zh_label: "自动包围曝光",
        en_label: "Auto bracket",
    },
];

const METERING_MODE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "未知",
        en_label: "Unknown",
    },
    EnumOption {
        value: 1,
        zh_label: "平均测光",
        en_label: "Average",
    },
    EnumOption {
        value: 2,
        zh_label: "中央重点平均测光",
        en_label: "Center-weighted average",
    },
    EnumOption {
        value: 3,
        zh_label: "点测光",
        en_label: "Spot",
    },
    EnumOption {
        value: 4,
        zh_label: "多点测光",
        en_label: "Multi-spot",
    },
    EnumOption {
        value: 5,
        zh_label: "评价/矩阵测光",
        en_label: "Multi-segment",
    },
    EnumOption {
        value: 6,
        zh_label: "局部测光",
        en_label: "Partial",
    },
    EnumOption {
        value: 255,
        zh_label: "其他",
        en_label: "Other",
    },
];

const FLASH_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0x00,
        zh_label: "未闪光",
        en_label: "No Flash",
    },
    EnumOption {
        value: 0x01,
        zh_label: "已闪光",
        en_label: "Fired",
    },
    EnumOption {
        value: 0x09,
        zh_label: "强制闪光",
        en_label: "On, Fired",
    },
    EnumOption {
        value: 0x10,
        zh_label: "关闭（未闪光）",
        en_label: "Off, Did not fire",
    },
    EnumOption {
        value: 0x18,
        zh_label: "自动（未闪光）",
        en_label: "Auto, Did not fire",
    },
    EnumOption {
        value: 0x19,
        zh_label: "自动（已闪光）",
        en_label: "Auto, Fired",
    },
    EnumOption {
        value: 0x20,
        zh_label: "无闪光功能",
        en_label: "No flash function",
    },
    EnumOption {
        value: 0x41,
        zh_label: "已闪光（防红眼）",
        en_label: "Fired, Red-eye reduction",
    },
];

const SCENE_CAPTURE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "标准",
        en_label: "Standard",
    },
    EnumOption {
        value: 1,
        zh_label: "风景",
        en_label: "Landscape",
    },
    EnumOption {
        value: 2,
        zh_label: "人像",
        en_label: "Portrait",
    },
    EnumOption {
        value: 3,
        zh_label: "夜景",
        en_label: "Night",
    },
];

const SENSITIVITY_TYPE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "未知",
        en_label: "Unknown",
    },
    EnumOption {
        value: 1,
        zh_label: "标准输出感光度 (SOS)",
        en_label: "Standard Output Sensitivity",
    },
    EnumOption {
        value: 2,
        zh_label: "推荐曝光指数 (REI)",
        en_label: "Recommended Exposure Index",
    },
    EnumOption {
        value: 3,
        zh_label: "ISO 速度",
        en_label: "ISO Speed",
    },
    EnumOption {
        value: 4,
        zh_label: "SOS 与 REI",
        en_label: "SOS and REI",
    },
    EnumOption {
        value: 5,
        zh_label: "SOS 与 ISO",
        en_label: "SOS and ISO Speed",
    },
    EnumOption {
        value: 6,
        zh_label: "REI 与 ISO",
        en_label: "REI and ISO Speed",
    },
    EnumOption {
        value: 7,
        zh_label: "SOS、REI 与 ISO",
        en_label: "SOS, REI and ISO Speed",
    },
];

const LIGHT_SOURCE_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "未知",
        en_label: "Unknown",
    },
    EnumOption {
        value: 1,
        zh_label: "日光",
        en_label: "Daylight",
    },
    EnumOption {
        value: 2,
        zh_label: "荧光灯",
        en_label: "Fluorescent",
    },
    EnumOption {
        value: 3,
        zh_label: "钨丝灯",
        en_label: "Tungsten (Incandescent)",
    },
    EnumOption {
        value: 4,
        zh_label: "闪光灯",
        en_label: "Flash",
    },
    EnumOption {
        value: 9,
        zh_label: "晴天",
        en_label: "Fine Weather",
    },
    EnumOption {
        value: 10,
        zh_label: "阴天",
        en_label: "Cloudy",
    },
    EnumOption {
        value: 11,
        zh_label: "阴影",
        en_label: "Shade",
    },
    EnumOption {
        value: 255,
        zh_label: "其他",
        en_label: "Other",
    },
];

const LOW_NORMAL_HIGH_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "正常",
        en_label: "Normal",
    },
    EnumOption {
        value: 1,
        zh_label: "低",
        en_label: "Low",
    },
    EnumOption {
        value: 2,
        zh_label: "高",
        en_label: "High",
    },
];

const GAIN_CONTROL_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "无",
        en_label: "None",
    },
    EnumOption {
        value: 1,
        zh_label: "低增益增加",
        en_label: "Low gain up",
    },
    EnumOption {
        value: 2,
        zh_label: "高增益增加",
        en_label: "High gain up",
    },
    EnumOption {
        value: 3,
        zh_label: "低增益减少",
        en_label: "Low gain down",
    },
    EnumOption {
        value: 4,
        zh_label: "高增益减少",
        en_label: "High gain down",
    },
];

const CUSTOM_RENDERED_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "正常处理",
        en_label: "Normal",
    },
    EnumOption {
        value: 1,
        zh_label: "自定义处理",
        en_label: "Custom",
    },
];

const RESOLUTION_UNIT_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 1,
        zh_label: "无单位",
        en_label: "None",
    },
    EnumOption {
        value: 2,
        zh_label: "英寸",
        en_label: "inches",
    },
    EnumOption {
        value: 3,
        zh_label: "厘米",
        en_label: "cm",
    },
];

const SENSING_METHOD_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 1,
        zh_label: "未定义",
        en_label: "Not defined",
    },
    EnumOption {
        value: 2,
        zh_label: "单片彩色区域传感器",
        en_label: "One-chip color area",
    },
    EnumOption {
        value: 3,
        zh_label: "双片彩色区域传感器",
        en_label: "Two-chip color area",
    },
    EnumOption {
        value: 4,
        zh_label: "三片彩色区域传感器",
        en_label: "Three-chip color area",
    },
    EnumOption {
        value: 5,
        zh_label: "彩色顺序区域传感器",
        en_label: "Color sequential area",
    },
    EnumOption {
        value: 7,
        zh_label: "三线性传感器",
        en_label: "Trilinear",
    },
    EnumOption {
        value: 8,
        zh_label: "彩色顺序线性传感器",
        en_label: "Color sequential linear",
    },
];

const ALTITUDE_REF_OPTIONS: &[EnumOption] = &[
    EnumOption {
        value: 0,
        zh_label: "海平面以上",
        en_label: "Above Sea Level",
    },
    EnumOption {
        value: 1,
        zh_label: "海平面以下",
        en_label: "Below Sea Level",
    },
];

#[allow(clippy::too_many_arguments)]
const fn rw_tag(
    id: &'static str,
    ifd_path: &'static str,
    english_name: &'static str,
    zh_label: &'static str,
    en_label: &'static str,
    category: TagCategory,
    is_common: bool,
    value_kind: ValueKind,
    placeholder_zh: &'static str,
    placeholder_en: &'static str,
    exif_tag_id: Option<u16>,
    enum_options: &'static [EnumOption],
) -> TagDef {
    TagDef {
        id,
        ifd_path,
        english_name,
        zh_label,
        en_label,
        category,
        is_common,
        value_kind,
        editability: Editability::ReadWrite,
        placeholder_zh,
        placeholder_en,
        writable_formats: FormatMask::V1_WRITABLE,
        exif_tag_id,
        enum_options,
    }
}

#[allow(clippy::too_many_arguments)]
const fn ro_tag(
    id: &'static str,
    ifd_path: &'static str,
    english_name: &'static str,
    zh_label: &'static str,
    en_label: &'static str,
    category: TagCategory,
    is_common: bool,
    value_kind: ValueKind,
    editability: Editability,
    exif_tag_id: Option<u16>,
    enum_options: &'static [EnumOption],
) -> TagDef {
    TagDef {
        id,
        ifd_path,
        english_name,
        zh_label,
        en_label,
        category,
        is_common,
        value_kind,
        editability,
        placeholder_zh: "只读",
        placeholder_en: "Read-only",
        writable_formats: FormatMask::NONE,
        exif_tag_id,
        enum_options,
    }
}

/// Canonical catalog of EXIF / XMP / IPTC / File / Composite tags.
pub const TAG_CATALOG: &[TagDef] = &[
    // --- Date & Time ---
    rw_tag(
        "exif.date_time_original",
        "ExifIFD:DateTimeOriginal",
        "DateTimeOriginal",
        "拍摄时间",
        "Date/Time Original",
        TagCategory::DateTime,
        true,
        ValueKind::DateTime,
        "2026:05:01 14:30:00",
        "2026:05:01 14:30:00",
        Some(0x9003),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.create_date",
        "ExifIFD:CreateDate",
        "CreateDate",
        "数字化时间",
        "Create Date",
        TagCategory::DateTime,
        true,
        ValueKind::DateTime,
        "2026:05:01 14:30:00",
        "2026:05:01 14:30:00",
        Some(0x9004),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.modify_date",
        "IFD0:ModifyDate",
        "ModifyDate",
        "修改时间",
        "Modify Date",
        TagCategory::DateTime,
        true,
        ValueKind::DateTime,
        "2026:05:01 14:30:00",
        "2026:05:01 14:30:00",
        Some(0x0132),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.offset_time_original",
        "ExifIFD:OffsetTimeOriginal",
        "OffsetTimeOriginal",
        "拍摄时区偏移",
        "Offset Time Original",
        TagCategory::DateTime,
        true,
        ValueKind::Offset,
        "+08:00",
        "+08:00",
        Some(0x9011),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.offset_time_digitized",
        "ExifIFD:OffsetTimeDigitized",
        "OffsetTimeDigitized",
        "数字化时区偏移",
        "Offset Time Digitized",
        TagCategory::DateTime,
        false,
        ValueKind::Offset,
        "+08:00",
        "+08:00",
        Some(0x9012),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.offset_time",
        "ExifIFD:OffsetTime",
        "OffsetTime",
        "修改时区偏移",
        "Offset Time",
        TagCategory::DateTime,
        false,
        ValueKind::Offset,
        "+08:00",
        "+08:00",
        Some(0x9010),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.subsec_time_original",
        "ExifIFD:SubSecTimeOriginal",
        "SubSecTimeOriginal",
        "拍摄毫秒",
        "Sub-Sec Time Original",
        TagCategory::DateTime,
        false,
        ValueKind::Text,
        "123",
        "123",
        Some(0x9291),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.subsec_time_digitized",
        "ExifIFD:SubSecTimeDigitized",
        "SubSecTimeDigitized",
        "数字化毫秒",
        "Sub-Sec Time Digitized",
        TagCategory::DateTime,
        false,
        ValueKind::Text,
        "123",
        "123",
        Some(0x9292),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.subsec_time",
        "ExifIFD:SubSecTime",
        "SubSecTime",
        "修改毫秒",
        "Sub-Sec Time",
        TagCategory::DateTime,
        false,
        ValueKind::Text,
        "123",
        "123",
        Some(0x9290),
        NO_OPTIONS,
    ),
    rw_tag(
        "gps.date_stamp",
        "GPS:GPSDateStamp",
        "GPSDateStamp",
        "GPS 日期",
        "GPS Date Stamp",
        TagCategory::DateTime,
        false,
        ValueKind::Text,
        "2026:05:01",
        "2026:05:01",
        Some(0x001D),
        NO_OPTIONS,
    ),
    rw_tag(
        "gps.time_stamp",
        "GPS:GPSTimeStamp",
        "GPSTimeStamp",
        "GPS UTC 时间",
        "GPS Time Stamp",
        TagCategory::DateTime,
        false,
        ValueKind::Text,
        "06:30:00",
        "06:30:00",
        Some(0x0007),
        NO_OPTIONS,
    ),
    // --- Camera ---
    rw_tag(
        "ifd0.make",
        "IFD0:Make",
        "Make",
        "相机制造商",
        "Camera Make",
        TagCategory::Camera,
        true,
        ValueKind::Text,
        "例如：SONY、Canon、Apple",
        "e.g. SONY, Canon, Apple",
        Some(0x010F),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.model",
        "IFD0:Model",
        "Model",
        "相机型号",
        "Camera Model",
        TagCategory::Camera,
        true,
        ValueKind::Text,
        "例如：ILCE-7M4",
        "e.g. ILCE-7M4",
        Some(0x0110),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.software",
        "IFD0:Software",
        "Software",
        "处理软件",
        "Software",
        TagCategory::Camera,
        true,
        ValueKind::Text,
        "例如：Adobe Lightroom Classic",
        "e.g. Adobe Lightroom Classic",
        Some(0x0131),
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.aux.firmware",
        "XMP-aux:Firmware",
        "Firmware",
        "固件版本",
        "Firmware",
        TagCategory::Camera,
        false,
        ValueKind::Text,
        "例如：3.01",
        "e.g. 3.01",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.body_serial_number",
        "ExifIFD:SerialNumber",
        "SerialNumber",
        "机身序列号",
        "Body Serial Number",
        TagCategory::Camera,
        false,
        ValueKind::Text,
        "机身底部序列号",
        "Camera body serial number",
        Some(0xA431),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.camera_owner_name",
        "ExifIFD:OwnerName",
        "OwnerName",
        "相机所有者",
        "Camera Owner",
        TagCategory::Camera,
        false,
        ValueKind::Text,
        "所有者姓名",
        "Owner name",
        Some(0xA430),
        NO_OPTIONS,
    ),
    // --- Lens ---
    rw_tag(
        "exif.lens_make",
        "ExifIFD:LensMake",
        "LensMake",
        "镜头制造商",
        "Lens Make",
        TagCategory::Lens,
        true,
        ValueKind::Text,
        "例如：Sony、SIGMA",
        "e.g. Sony, SIGMA",
        Some(0xA433),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.lens_model",
        "ExifIFD:LensModel",
        "LensModel",
        "镜头型号",
        "Lens Model",
        TagCategory::Lens,
        true,
        ValueKind::Text,
        "例如：FE 35mm F1.4 GM",
        "e.g. FE 35mm F1.4 GM",
        Some(0xA434),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.lens_serial_number",
        "ExifIFD:LensSerialNumber",
        "LensSerialNumber",
        "镜头序列号",
        "Lens Serial Number",
        TagCategory::Lens,
        false,
        ValueKind::Text,
        "镜头序列号",
        "Lens serial number",
        Some(0xA435),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.lens_info",
        "ExifIFD:LensInfo",
        "LensInfo",
        "镜头规格",
        "Lens Info",
        TagCategory::Lens,
        false,
        ValueKind::Text,
        "24-70mm f/2.8",
        "24-70mm f/2.8",
        Some(0xA432),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.focal_length",
        "ExifIFD:FocalLength",
        "FocalLength",
        "焦距",
        "Focal Length",
        TagCategory::Lens,
        true,
        ValueKind::Rational,
        "例如：35 或 50mm",
        "e.g. 35 or 50mm",
        Some(0x920A),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.focal_length_35mm",
        "ExifIFD:FocalLengthIn35mmFormat",
        "FocalLengthIn35mmFormat",
        "等效 35mm 焦距",
        "35mm Equivalent Focal Length",
        TagCategory::Lens,
        true,
        ValueKind::U16,
        "例如：50",
        "e.g. 50",
        Some(0xA405),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.max_aperture_value",
        "ExifIFD:MaxApertureValue",
        "MaxApertureValue",
        "最大光圈",
        "Max Aperture Value",
        TagCategory::Lens,
        false,
        ValueKind::Rational,
        "例如：1.4",
        "e.g. 1.4",
        Some(0x9205),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.digital_zoom_ratio",
        "ExifIFD:DigitalZoomRatio",
        "DigitalZoomRatio",
        "数码变焦倍率",
        "Digital Zoom Ratio",
        TagCategory::Lens,
        false,
        ValueKind::Rational,
        "例如：1 或 2.0",
        "e.g. 1 or 2.0",
        Some(0xA404),
        NO_OPTIONS,
    ),
    // --- Exposure ---
    rw_tag(
        "exif.exposure_time",
        "ExifIFD:ExposureTime",
        "ExposureTime",
        "快门速度",
        "Exposure Time",
        TagCategory::Exposure,
        true,
        ValueKind::Rational,
        "例如：1/125 或 0.008",
        "e.g. 1/125 or 0.008",
        Some(0x829A),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.f_number",
        "ExifIFD:FNumber",
        "FNumber",
        "光圈",
        "F-Number",
        TagCategory::Exposure,
        true,
        ValueKind::Rational,
        "例如：2.8 或 f/1.8",
        "e.g. 2.8 or f/1.8",
        Some(0x829D),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.iso",
        "ExifIFD:ISO",
        "ISO",
        "感光度 (ISO)",
        "ISO",
        TagCategory::Exposure,
        true,
        ValueKind::U32,
        "例如：100、800",
        "e.g. 100, 800",
        Some(0x8827),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.exposure_compensation",
        "ExifIFD:ExposureCompensation",
        "ExposureCompensation",
        "曝光补偿",
        "Exposure Compensation",
        TagCategory::Exposure,
        true,
        ValueKind::Rational,
        "例如：-1/3、+0.7 EV",
        "e.g. -1/3, +0.7 EV",
        Some(0x9204),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.exposure_program",
        "ExifIFD:ExposureProgram",
        "ExposureProgram",
        "曝光程序",
        "Exposure Program",
        TagCategory::Exposure,
        true,
        ValueKind::Enum,
        "选择曝光程序",
        "Select exposure program",
        Some(0x8822),
        EXPOSURE_PROGRAM_OPTIONS,
    ),
    rw_tag(
        "exif.exposure_mode",
        "ExifIFD:ExposureMode",
        "ExposureMode",
        "曝光模式",
        "Exposure Mode",
        TagCategory::Exposure,
        false,
        ValueKind::Enum,
        "选择曝光模式",
        "Select exposure mode",
        Some(0xA402),
        EXPOSURE_MODE_OPTIONS,
    ),
    rw_tag(
        "exif.metering_mode",
        "ExifIFD:MeteringMode",
        "MeteringMode",
        "测光模式",
        "Metering Mode",
        TagCategory::Exposure,
        true,
        ValueKind::Enum,
        "选择测光模式",
        "Select metering mode",
        Some(0x9207),
        METERING_MODE_OPTIONS,
    ),
    rw_tag(
        "exif.flash",
        "ExifIFD:Flash",
        "Flash",
        "闪光灯",
        "Flash",
        TagCategory::Exposure,
        true,
        ValueKind::Enum,
        "选择闪光灯状态",
        "Select flash status",
        Some(0x9209),
        FLASH_OPTIONS,
    ),
    rw_tag(
        "exif.sensitivity_type",
        "ExifIFD:SensitivityType",
        "SensitivityType",
        "感光度类型",
        "Sensitivity Type",
        TagCategory::Exposure,
        false,
        ValueKind::Enum,
        "选择感光度标准",
        "Select sensitivity type",
        Some(0x8830),
        SENSITIVITY_TYPE_OPTIONS,
    ),
    rw_tag(
        "exif.recommended_exposure_index",
        "ExifIFD:RecommendedExposureIndex",
        "RecommendedExposureIndex",
        "推荐曝光指数 (REI)",
        "Recommended Exposure Index",
        TagCategory::Exposure,
        false,
        ValueKind::U32,
        "扩展 ISO 数值",
        "Extended ISO value",
        Some(0x8832),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.scene_capture_type",
        "ExifIFD:SceneCaptureType",
        "SceneCaptureType",
        "场景拍摄类型",
        "Scene Capture Type",
        TagCategory::Exposure,
        false,
        ValueKind::Enum,
        "选择场景类型",
        "Select scene type",
        Some(0xA406),
        SCENE_CAPTURE_OPTIONS,
    ),
    ro_tag(
        "exif.shutter_speed_value",
        "ExifIFD:ShutterSpeedValue",
        "ShutterSpeedValue",
        "快门速度值 (APEX)",
        "Shutter Speed Value (APEX)",
        TagCategory::Exposure,
        false,
        ValueKind::Rational,
        Editability::ReadOnlyDerived,
        Some(0x9201),
        NO_OPTIONS,
    ),
    ro_tag(
        "exif.aperture_value",
        "ExifIFD:ApertureValue",
        "ApertureValue",
        "光圈值 (APEX)",
        "Aperture Value (APEX)",
        TagCategory::Exposure,
        false,
        ValueKind::Rational,
        Editability::ReadOnlyDerived,
        Some(0x9202),
        NO_OPTIONS,
    ),
    ro_tag(
        "exif.brightness_value",
        "ExifIFD:BrightnessValue",
        "BrightnessValue",
        "亮度值 (APEX)",
        "Brightness Value (APEX)",
        TagCategory::Exposure,
        false,
        ValueKind::Rational,
        Editability::ReadOnlyDerived,
        Some(0x9203),
        NO_OPTIONS,
    ),
    // --- Color & White Balance ---
    rw_tag(
        "exif.color_space",
        "ExifIFD:ColorSpace",
        "ColorSpace",
        "色彩空间",
        "Color Space",
        TagCategory::Color,
        true,
        ValueKind::Enum,
        "选择色彩空间",
        "Select color space",
        Some(0xA001),
        COLOR_SPACE_OPTIONS,
    ),
    rw_tag(
        "exif.white_balance",
        "ExifIFD:WhiteBalance",
        "WhiteBalance",
        "白平衡",
        "White Balance",
        TagCategory::Color,
        true,
        ValueKind::Enum,
        "选择白平衡模式",
        "Select white balance",
        Some(0xA403),
        WHITE_BALANCE_OPTIONS,
    ),
    rw_tag(
        "exif.light_source",
        "ExifIFD:LightSource",
        "LightSource",
        "光源",
        "Light Source",
        TagCategory::Color,
        false,
        ValueKind::Enum,
        "选择光源类型",
        "Select light source",
        Some(0x9208),
        LIGHT_SOURCE_OPTIONS,
    ),
    rw_tag(
        "exif.contrast",
        "ExifIFD:Contrast",
        "Contrast",
        "对比度",
        "Contrast",
        TagCategory::Color,
        false,
        ValueKind::Enum,
        "选择对比度",
        "Select contrast",
        Some(0xA408),
        LOW_NORMAL_HIGH_OPTIONS,
    ),
    rw_tag(
        "exif.saturation",
        "ExifIFD:Saturation",
        "Saturation",
        "饱和度",
        "Saturation",
        TagCategory::Color,
        false,
        ValueKind::Enum,
        "选择饱和度",
        "Select saturation",
        Some(0xA409),
        LOW_NORMAL_HIGH_OPTIONS,
    ),
    rw_tag(
        "exif.sharpness",
        "ExifIFD:Sharpness",
        "Sharpness",
        "锐度",
        "Sharpness",
        TagCategory::Color,
        false,
        ValueKind::Enum,
        "选择锐度",
        "Select sharpness",
        Some(0xA40A),
        LOW_NORMAL_HIGH_OPTIONS,
    ),
    rw_tag(
        "exif.gain_control",
        "ExifIFD:GainControl",
        "GainControl",
        "增益控制",
        "Gain Control",
        TagCategory::Color,
        false,
        ValueKind::Enum,
        "选择增益控制",
        "Select gain control",
        Some(0xA407),
        GAIN_CONTROL_OPTIONS,
    ),
    rw_tag(
        "exif.custom_rendered",
        "ExifIFD:CustomRendered",
        "CustomRendered",
        "自定义渲染",
        "Custom Rendered",
        TagCategory::Color,
        false,
        ValueKind::Enum,
        "选择渲染模式",
        "Select rendering mode",
        Some(0xA401),
        CUSTOM_RENDERED_OPTIONS,
    ),
    ro_tag(
        "exif.gamma",
        "ExifIFD:Gamma",
        "Gamma",
        "伽马值",
        "Gamma",
        TagCategory::Color,
        false,
        ValueKind::Rational,
        Editability::ReadOnlyDerived,
        Some(0xA500),
        NO_OPTIONS,
    ),
    // --- Image ---
    rw_tag(
        "ifd0.orientation",
        "IFD0:Orientation",
        "Orientation",
        "方向",
        "Orientation",
        TagCategory::Image,
        true,
        ValueKind::Enum,
        "选择 EXIF 方向 (1–8)",
        "Select EXIF orientation (1–8)",
        Some(0x0112),
        ORIENTATION_OPTIONS,
    ),
    ro_tag(
        "exif.exif_image_width",
        "ExifIFD:ExifImageWidth",
        "ExifImageWidth",
        "EXIF 图像宽度",
        "EXIF Image Width",
        TagCategory::Image,
        true,
        ValueKind::U32,
        Editability::ReadOnlyDerived,
        Some(0xA002),
        NO_OPTIONS,
    ),
    ro_tag(
        "exif.exif_image_height",
        "ExifIFD:ExifImageHeight",
        "ExifImageHeight",
        "EXIF 图像高度",
        "EXIF Image Height",
        TagCategory::Image,
        true,
        ValueKind::U32,
        Editability::ReadOnlyDerived,
        Some(0xA003),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.x_resolution",
        "IFD0:XResolution",
        "XResolution",
        "水平分辨率",
        "X Resolution",
        TagCategory::Image,
        false,
        ValueKind::Rational,
        "例如：300",
        "e.g. 300",
        Some(0x011A),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.y_resolution",
        "IFD0:YResolution",
        "YResolution",
        "垂直分辨率",
        "Y Resolution",
        TagCategory::Image,
        false,
        ValueKind::Rational,
        "例如：300",
        "e.g. 300",
        Some(0x011B),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.resolution_unit",
        "IFD0:ResolutionUnit",
        "ResolutionUnit",
        "分辨率单位",
        "Resolution Unit",
        TagCategory::Image,
        false,
        ValueKind::Enum,
        "选择单位",
        "Select unit",
        Some(0x0128),
        RESOLUTION_UNIT_OPTIONS,
    ),
    rw_tag(
        "exif.subject_distance",
        "ExifIFD:SubjectDistance",
        "SubjectDistance",
        "对焦距离",
        "Subject Distance",
        TagCategory::Image,
        false,
        ValueKind::Rational,
        "单位：米，例如 2.5",
        "Meters, e.g. 2.5",
        Some(0x9206),
        NO_OPTIONS,
    ),
    ro_tag(
        "exif.sensing_method",
        "ExifIFD:SensingMethod",
        "SensingMethod",
        "传感器类型",
        "Sensing Method",
        TagCategory::Image,
        false,
        ValueKind::Enum,
        Editability::ReadOnlyContainer,
        Some(0xA217),
        SENSING_METHOD_OPTIONS,
    ),
    ro_tag(
        "exif.exif_version",
        "ExifIFD:ExifVersion",
        "ExifVersion",
        "EXIF 版本",
        "EXIF Version",
        TagCategory::Image,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        Some(0x9000),
        NO_OPTIONS,
    ),
    ro_tag(
        "exif.components_configuration",
        "ExifIFD:ComponentsConfiguration",
        "ComponentsConfiguration",
        "分量配置",
        "Components Configuration",
        TagCategory::Image,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        Some(0x9101),
        NO_OPTIONS,
    ),
    ro_tag(
        "exif.compressed_bits_per_pixel",
        "ExifIFD:CompressedBitsPerPixel",
        "CompressedBitsPerPixel",
        "压缩率 (bpp)",
        "Compressed Bits Per Pixel",
        TagCategory::Image,
        false,
        ValueKind::Rational,
        Editability::ReadOnlyDerived,
        Some(0x9102),
        NO_OPTIONS,
    ),
    // --- Location ---
    rw_tag(
        "gps.latitude",
        "GPS:GPSLatitude",
        "GPSLatitude",
        "纬度",
        "GPS Latitude",
        TagCategory::Location,
        true,
        ValueKind::GpsCoord,
        "例如：31.230416 或 31°13'49.5\"N",
        "e.g. 31.230416 or 31°13'49.5\"N",
        Some(0x0002),
        NO_OPTIONS,
    ),
    rw_tag(
        "gps.longitude",
        "GPS:GPSLongitude",
        "GPSLongitude",
        "经度",
        "GPS Longitude",
        TagCategory::Location,
        true,
        ValueKind::GpsCoord,
        "例如：121.473701 或 121°28'25.3\"E",
        "e.g. 121.473701 or 121°28'25.3\"E",
        Some(0x0004),
        NO_OPTIONS,
    ),
    rw_tag(
        "gps.altitude",
        "GPS:GPSAltitude",
        "GPSAltitude",
        "海拔高度",
        "GPS Altitude",
        TagCategory::Location,
        true,
        ValueKind::F64,
        "单位：米，例如 12.5",
        "Meters, e.g. 12.5",
        Some(0x0006),
        NO_OPTIONS,
    ),
    rw_tag(
        "gps.altitude_ref",
        "GPS:GPSAltitudeRef",
        "GPSAltitudeRef",
        "海拔基准",
        "GPS Altitude Ref",
        TagCategory::Location,
        false,
        ValueKind::Enum,
        "海平面以上 / 以下",
        "Above / below sea level",
        Some(0x0005),
        ALTITUDE_REF_OPTIONS,
    ),
    rw_tag(
        "gps.img_direction",
        "GPS:GPSImgDirection",
        "GPSImgDirection",
        "拍摄方位角",
        "GPS Image Direction",
        TagCategory::Location,
        false,
        ValueKind::F64,
        "0–360 度",
        "0–360 degrees",
        Some(0x0011),
        NO_OPTIONS,
    ),
    rw_tag(
        "gps.speed",
        "GPS:GPSSpeed",
        "GPSSpeed",
        "移动速度",
        "GPS Speed",
        TagCategory::Location,
        false,
        ValueKind::F64,
        "例如：0.0",
        "e.g. 0.0",
        Some(0x000D),
        NO_OPTIONS,
    ),
    rw_tag(
        "gps.processing_method",
        "GPS:GPSProcessingMethod",
        "GPSProcessingMethod",
        "定位方式",
        "GPS Processing Method",
        TagCategory::Location,
        false,
        ValueKind::Text,
        "例如：GPS、CELLID",
        "e.g. GPS, CELLID",
        Some(0x001B),
        NO_OPTIONS,
    ),
    ro_tag(
        "gps.version_id",
        "GPS:GPSVersionID",
        "GPSVersionID",
        "GPS 版本",
        "GPS Version ID",
        TagCategory::Location,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        Some(0x0000),
        NO_OPTIONS,
    ),
    // --- Description & Rights ---
    rw_tag(
        "ifd0.artist",
        "IFD0:Artist",
        "Artist",
        "作者",
        "Artist",
        TagCategory::Description,
        true,
        ValueKind::Text,
        "摄影师姓名",
        "Photographer name",
        Some(0x013B),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.copyright",
        "IFD0:Copyright",
        "Copyright",
        "版权",
        "Copyright",
        TagCategory::Description,
        true,
        ValueKind::Text,
        "例如：© 2026 张三",
        "e.g. © 2026 Jane Doe",
        Some(0x8298),
        NO_OPTIONS,
    ),
    rw_tag(
        "ifd0.image_description",
        "IFD0:ImageDescription",
        "ImageDescription",
        "图像描述",
        "Image Description",
        TagCategory::Description,
        true,
        ValueKind::Text,
        "添加照片描述…",
        "Add image description…",
        Some(0x010E),
        NO_OPTIONS,
    ),
    rw_tag(
        "exif.user_comment",
        "ExifIFD:UserComment",
        "UserComment",
        "用户备注",
        "User Comment",
        TagCategory::Description,
        true,
        ValueKind::Text,
        "纯文本备注（结构化/超大内容自动只读）",
        "Plain text comment (large/JSON payloads are read-only)",
        Some(0x9286),
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.dc.title",
        "XMP-dc:Title",
        "Title",
        "标题",
        "Title",
        TagCategory::Description,
        true,
        ValueKind::Text,
        "添加标题…",
        "Add title…",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.dc.description",
        "XMP-dc:Description",
        "Description",
        "XMP 描述",
        "Description",
        TagCategory::Description,
        true,
        ValueKind::Text,
        "添加说明…",
        "Add caption or description…",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.dc.creator",
        "XMP-dc:Creator",
        "Creator",
        "创作者列表",
        "Creator",
        TagCategory::Description,
        false,
        ValueKind::StringList,
        "多个创作者用逗号分隔",
        "Comma-separated creators",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.dc.rights",
        "XMP-dc:Rights",
        "Rights",
        "权利声明",
        "Rights",
        TagCategory::Description,
        false,
        ValueKind::Text,
        "版权或授权协议",
        "Copyright or license notice",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "iptc.headline",
        "IPTC:Headline",
        "Headline",
        "新闻标题",
        "Headline",
        TagCategory::Description,
        false,
        ValueKind::Text,
        "简短标题",
        "Short headline",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "iptc.city",
        "IPTC:City",
        "City",
        "城市",
        "City",
        TagCategory::Description,
        false,
        ValueKind::Text,
        "拍摄城市",
        "City name",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "iptc.country",
        "IPTC:Country-PrimaryLocationName",
        "Country-PrimaryLocationName",
        "国家/地区",
        "Country / Region",
        TagCategory::Description,
        false,
        ValueKind::Text,
        "拍摄国家或地区",
        "Country or region",
        None,
        NO_OPTIONS,
    ),
    // --- Organization & Rating ---
    rw_tag(
        "xmp.xmp.rating",
        "XMP-xmp:Rating",
        "Rating",
        "评分",
        "Rating",
        TagCategory::Organization,
        true,
        ValueKind::I32,
        "0–5 星",
        "0–5 stars",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.xmp.label",
        "XMP-xmp:Label",
        "Label",
        "颜色标签",
        "Label",
        TagCategory::Organization,
        true,
        ValueKind::Text,
        "例如：Red、Yellow、精选",
        "e.g. Red, Yellow, Pick",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.dc.subject",
        "XMP-dc:Subject",
        "Subject",
        "关键词",
        "Keywords",
        TagCategory::Organization,
        true,
        ValueKind::StringList,
        "多个关键词用逗号分隔",
        "Comma-separated keywords",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.xmp.create_date",
        "XMP-xmp:CreateDate",
        "CreateDate",
        "XMP 创建时间",
        "XMP Create Date",
        TagCategory::Organization,
        false,
        ValueKind::DateTime,
        "2026:05:01 14:30:00",
        "2026:05:01 14:30:00",
        None,
        NO_OPTIONS,
    ),
    rw_tag(
        "xmp.xmp.modify_date",
        "XMP-xmp:ModifyDate",
        "ModifyDate",
        "XMP 修改时间",
        "XMP Modify Date",
        TagCategory::Organization,
        false,
        ValueKind::DateTime,
        "2026:05:01 14:30:00",
        "2026:05:01 14:30:00",
        None,
        NO_OPTIONS,
    ),
    // --- File & Container (Read-Only) ---
    ro_tag(
        "file.file_type",
        "File:FileType",
        "FileType",
        "文件类型",
        "File Type",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.file_type_extension",
        "File:FileTypeExtension",
        "FileTypeExtension",
        "文件扩展名",
        "File Type Extension",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.mime_type",
        "File:MIMEType",
        "MIMEType",
        "MIME 类型",
        "MIME Type",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.exif_byte_order",
        "File:ExifByteOrder",
        "ExifByteOrder",
        "EXIF 字节序",
        "EXIF Byte Order",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.encoding_process",
        "File:EncodingProcess",
        "EncodingProcess",
        "编码方式",
        "Encoding Process",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.bits_per_sample",
        "File:BitsPerSample",
        "BitsPerSample",
        "采样位深",
        "Bits Per Sample",
        TagCategory::Container,
        false,
        ValueKind::U16,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.color_components",
        "File:ColorComponents",
        "ColorComponents",
        "色彩通道数",
        "Color Components",
        TagCategory::Container,
        false,
        ValueKind::U16,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.ycbcr_sub_sampling",
        "File:YCbCrSubSampling",
        "YCbCrSubSampling",
        "色度子采样",
        "YCbCr Sub-Sampling",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.image_width",
        "File:ImageWidth",
        "ImageWidth",
        "文件图像宽度",
        "File Image Width",
        TagCategory::Container,
        false,
        ValueKind::U32,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.image_height",
        "File:ImageHeight",
        "ImageHeight",
        "文件图像高度",
        "File Image Height",
        TagCategory::Container,
        false,
        ValueKind::U32,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "xmp.xmp_toolkit",
        "XMP-x:XMPToolkit",
        "XMPToolkit",
        "XMP 工具包",
        "XMP Toolkit",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "file.current_iptc_digest",
        "File:CurrentIPTCDigest",
        "CurrentIPTCDigest",
        "IPTC 摘要",
        "Current IPTC Digest",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyDerived,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "exif.maker_note",
        "ExifIFD:MakerNote",
        "MakerNote",
        "厂商私有数据",
        "Maker Note",
        TagCategory::Container,
        false,
        ValueKind::Text,
        Editability::ReadOnlyContainer,
        Some(0x927C),
        NO_OPTIONS,
    ),
    // --- Composite / Derived (Read-Only) ---
    ro_tag(
        "composite.image_size",
        "Composite:ImageSize",
        "ImageSize",
        "图像尺寸",
        "Image Size",
        TagCategory::Composite,
        true,
        ValueKind::Text,
        Editability::ReadOnlyDerived,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "composite.megapixels",
        "Composite:Megapixels",
        "Megapixels",
        "像素数 (MP)",
        "Megapixels",
        TagCategory::Composite,
        true,
        ValueKind::F64,
        Editability::ReadOnlyDerived,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "composite.image_data_hash",
        "Composite:ImageDataHash",
        "ImageDataHash",
        "图像数据哈希",
        "Image Data Hash",
        TagCategory::Composite,
        false,
        ValueKind::Text,
        Editability::ReadOnlyDerived,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "composite.aperture",
        "Composite:Aperture",
        "Aperture",
        "综合光圈",
        "Aperture",
        TagCategory::Composite,
        false,
        ValueKind::F64,
        Editability::ReadOnlyDerived,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "composite.shutter_speed",
        "Composite:ShutterSpeed",
        "ShutterSpeed",
        "综合快门",
        "Shutter Speed",
        TagCategory::Composite,
        false,
        ValueKind::Text,
        Editability::ReadOnlyDerived,
        None,
        NO_OPTIONS,
    ),
    ro_tag(
        "composite.scale_factor_35efl",
        "Composite:ScaleFactor35efl",
        "ScaleFactor35efl",
        "画幅等效系数",
        "35mm Scale Factor",
        TagCategory::Composite,
        false,
        ValueKind::F64,
        Editability::ReadOnlyDerived,
        None,
        NO_OPTIONS,
    ),
];

/// Looks up a tag definition by its canonical stable `id`.
pub fn find_tag_by_id(id: &str) -> Option<&'static TagDef> {
    TAG_CATALOG.iter().find(|tag| tag.id == id)
}

/// Looks up a tag definition by its IFD/namespace path (ASCII case-insensitive).
pub fn find_tag_by_ifd_path(ifd_path: &str) -> Option<&'static TagDef> {
    TAG_CATALOG
        .iter()
        .find(|tag| tag.ifd_path.eq_ignore_ascii_case(ifd_path))
}

/// Returns all catalog tags in `category`, optionally restricted to `is_common`.
pub fn tags_by_category(category: TagCategory, common_only: bool) -> Vec<&'static TagDef> {
    TAG_CATALOG
        .iter()
        .filter(|tag| tag.category == category && (!common_only || tag.is_common))
        .collect()
}

/// Searches [`TAG_CATALOG`] by Chinese label, English label, tag name, IFD path,
/// canonical ID, or placeholder text.
pub fn search_tags(query: &str, common_only: bool) -> Vec<&'static TagDef> {
    search_tags_with_values(query, common_only, &[])
}

/// Searches [`TAG_CATALOG`] using both tag metadata and current tag values.
pub fn search_tags_with_values<'a>(
    query: &str,
    common_only: bool,
    values: &[TagValue<'a>],
) -> Vec<&'static TagDef> {
    let needle = query.trim().to_lowercase();
    TAG_CATALOG
        .iter()
        .filter(|tag| !common_only || tag.is_common)
        .filter(|tag| {
            if needle.is_empty() {
                return true;
            }
            tag_matches_needle(tag, &needle)
                || values.iter().any(|tv| {
                    tv.tag_id == tag.id
                        && !tv.value.trim().is_empty()
                        && tv.value.to_lowercase().contains(&needle)
                })
        })
        .collect()
}

fn tag_matches_needle(tag: &TagDef, needle: &str) -> bool {
    tag.id.to_lowercase().contains(needle)
        || tag.ifd_path.to_lowercase().contains(needle)
        || tag.english_name.to_lowercase().contains(needle)
        || tag.en_label.to_lowercase().contains(needle)
        || tag.zh_label.to_lowercase().contains(needle)
        || tag.placeholder_en.to_lowercase().contains(needle)
        || tag.placeholder_zh.to_lowercase().contains(needle)
}

/// Partitions `catalog` tags into `defined` (non-empty value present) and
/// `undefined` (missing or whitespace-only value).
///
/// If multiple entries share the same `tag_id`, the last non-empty value wins.
pub fn partition_defined_undefined<'a>(
    catalog: &[&'static TagDef],
    values: &[TagValue<'a>],
) -> TagPartition<'a> {
    let mut defined = Vec::new();
    let mut undefined = Vec::new();

    for &tag in catalog {
        let matched = values
            .iter()
            .rev()
            .find(|tv| tv.tag_id == tag.id && !tv.value.trim().is_empty());
        if let Some(tv) = matched {
            defined.push(DefinedTag {
                tag,
                value: tv.value,
            });
        } else {
            undefined.push(tag);
        }
    }

    TagPartition { defined, undefined }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    #[test]
    fn catalog_has_60_plus_unique_tags_and_valid_writability_invariants() {
        assert!(
            TAG_CATALOG.len() >= 60,
            "expected >= 60 tags, got {}",
            TAG_CATALOG.len()
        );
        let mut ids = BTreeSet::new();
        let mut paths = BTreeSet::new();
        for tag in TAG_CATALOG {
            assert!(ids.insert(tag.id), "duplicate tag id: {}", tag.id);
            assert!(
                paths.insert(tag.ifd_path),
                "duplicate ifd_path: {}",
                tag.ifd_path
            );
            assert!(!tag.zh_label.is_empty(), "empty zh_label: {}", tag.id);
            assert!(!tag.en_label.is_empty(), "empty en_label: {}", tag.id);
            assert!(!tag.english_name.is_empty(), "empty name: {}", tag.id);

            match tag.editability {
                Editability::ReadWrite => {
                    assert!(
                        !tag.writable_formats.supports(ImageFormat::Heif),
                        "HEIF must be read-only in v1: {}",
                        tag.id
                    );
                    assert!(
                        !tag.writable_formats.supports(ImageFormat::Avif),
                        "AVIF must be read-only in v1: {}",
                        tag.id
                    );
                    assert!(
                        !tag.writable_formats.supports(ImageFormat::Gif),
                        "GIF must be read-only in v1: {}",
                        tag.id
                    );
                    assert_eq!(
                        tag.writable_formats,
                        FormatMask::V1_WRITABLE,
                        "expected JPEG/PNG/WebP writability on {}",
                        tag.id
                    );
                }
                Editability::ReadOnlyDerived | Editability::ReadOnlyContainer => {
                    assert_eq!(
                        tag.writable_formats,
                        FormatMask::NONE,
                        "read-only tag must not claim writable formats: {}",
                        tag.id
                    );
                }
            }
        }
    }

    #[test]
    fn search_matches_chinese_english_ifd_path_value_and_common_only() {
        let zh = search_tags("镜头制造商", false);
        assert!(zh.iter().any(|t| t.id == "exif.lens_make"));

        let en = search_tags("exposure time", false);
        assert!(en.iter().any(|t| t.id == "exif.exposure_time"));

        let ifd = search_tags("XMP-dc:Title", false);
        assert!(ifd.iter().any(|t| t.id == "xmp.dc.title"));

        let common_firmware = search_tags("Firmware", true);
        assert!(common_firmware.is_empty());
        let all_firmware = search_tags("Firmware", false);
        assert!(all_firmware.iter().any(|t| t.id == "xmp.aux.firmware"));

        let all_common = search_tags("", true);
        let all_tags = search_tags("", false);
        assert!(all_common.len() < all_tags.len());
        assert!(all_common.iter().all(|t| t.is_common));

        let values = [TagValue {
            tag_id: "exif.lens_model",
            value: "FE 35mm F1.4 GM",
        }];
        let by_value = search_tags_with_values("35mm f1.4", true, &values);
        assert!(by_value.iter().any(|t| t.id == "exif.lens_model"));
    }

    #[test]
    fn partition_splits_defined_and_undefined_and_ignores_blank_values() {
        let subset = search_tags("", true);
        let values = [
            TagValue {
                tag_id: "ifd0.make",
                value: "SONY",
            },
            TagValue {
                tag_id: "ifd0.model",
                value: "   ",
            },
            TagValue {
                tag_id: "xmp.xmp.rating",
                value: "5",
            },
        ];
        let part = partition_defined_undefined(&subset, &values);
        assert_eq!(part.defined.len(), 2);
        assert!(
            part.defined
                .iter()
                .any(|d| d.tag.id == "ifd0.make" && d.value == "SONY")
        );
        assert!(
            part.defined
                .iter()
                .any(|d| d.tag.id == "xmp.xmp.rating" && d.value == "5")
        );
        assert!(part.undefined.iter().any(|t| t.id == "ifd0.model"));
        assert_eq!(part.defined.len() + part.undefined.len(), subset.len());
    }

    #[test]
    fn format_writability_and_edit_state_enforce_heif_and_user_comment_rules() {
        let make = find_tag_by_id("ifd0.make").unwrap();
        assert_eq!(
            tag_edit_state(make, ImageFormat::Jpeg, None),
            TagEditState::ReadWriteInPlace
        );
        assert_eq!(
            tag_edit_state(make, ImageFormat::Png, None),
            TagEditState::ReadWriteInPlace
        );
        assert_eq!(
            tag_edit_state(make, ImageFormat::WebP, None),
            TagEditState::ReadWriteInPlace
        );
        assert_eq!(
            tag_edit_state(make, ImageFormat::Heif, None),
            TagEditState::ReadWriteSidecarOnly
        );
        assert_eq!(
            tag_edit_state(make, ImageFormat::Avif, None),
            TagEditState::ReadWriteSidecarOnly
        );
        assert_eq!(
            tag_edit_state(make, ImageFormat::Gif, None),
            TagEditState::ReadWriteSidecarOnly
        );
        assert_eq!(
            tag_edit_state(make, ImageFormat::Unknown, None),
            TagEditState::ReadOnlyUnsupportedFormat
        );

        let comment = find_tag_by_id("exif.user_comment").unwrap();
        assert_eq!(
            tag_edit_state(comment, ImageFormat::Jpeg, Some("Sunset in Shanghai")),
            TagEditState::ReadWriteInPlace
        );
        assert_eq!(
            tag_edit_state(comment, ImageFormat::Jpeg, Some(r#"{"ai":"gen"}"#)),
            TagEditState::ReadOnlyUnsafePayload
        );

        let megapixels = find_tag_by_id("composite.megapixels").unwrap();
        assert_eq!(
            tag_edit_state(megapixels, ImageFormat::Jpeg, Some("24.0")),
            TagEditState::ReadOnlyDerived
        );
        let file_type = find_tag_by_id("file.file_type").unwrap();
        assert_eq!(
            tag_edit_state(file_type, ImageFormat::Jpeg, Some("JPEG")),
            TagEditState::ReadOnlyContainer
        );
    }
}
