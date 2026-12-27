// 移植自 CPython 3.12.3 的 Objects/stringlib/unicode_format.h（https://github.com/python/cpython），用 Rust 改写，取值只支持字符串。
// Python Software Foundation License 2，Copyright (c) 2001-2023 Python Software Foundation。许可证全文见仓库根目录的 THIRD-PARTY-NOTICES.md。

//! 字符串模板渲染（`str.format_map` 语法），取值全部是字符串（hb rules 模板用）。
//!
//! 支持：字面量与 `{{`/`}}`、字段名的属性与下标、`!r`/`!s`/`!a` 转换
//! （repr 按 Unicode 15.0 的可打印性转义）、嵌套的格式说明（最多两层）、任意 Unicode 十进制数字写的下标与宽度，
//! 以及字符串的格式说明（填充、对齐、宽度、精度与各种报错）。
//! 只有取到字符串对象的真实属性（结果是方法对象，文本含内存地址）与超大宽度（会分配巨大的字符串）
//! 返回 `Unsupported(说明)`，调用方在副作用之前报错。

pub enum FmtError {
    /// 不支持的写法（说明文字）。
    Unsupported(String),
    /// (异常类型, 说明)
    Py(&'static str, String),
}

fn value_error(msg: &str) -> FmtError {
    FmtError::Py("ValueError", msg.to_string())
}

const STR_ATTRS: [&str; 81] = [
    "__add__", "__class__", "__contains__", "__delattr__", "__dir__", "__doc__", "__eq__", "__format__", "__ge__",
    "__getattribute__", "__getitem__", "__getnewargs__", "__getstate__", "__gt__", "__hash__", "__init__",
    "__init_subclass__", "__iter__", "__le__", "__len__", "__lt__", "__mod__", "__mul__", "__ne__", "__new__",
    "__reduce__", "__reduce_ex__", "__repr__", "__rmod__", "__rmul__", "__setattr__", "__sizeof__", "__str__",
    "__subclasshook__", "capitalize", "casefold", "center", "count", "encode", "endswith", "expandtabs", "find",
    "format", "format_map", "index", "isalnum", "isalpha", "isascii", "isdecimal", "isdigit", "isidentifier",
    "islower", "isnumeric", "isprintable", "isspace", "istitle", "isupper", "join", "ljust", "lower", "lstrip",
    "maketrans", "partition", "removeprefix", "removesuffix", "replace", "rfind", "rindex", "rjust", "rpartition",
    "rsplit", "rstrip", "split", "splitlines", "startswith", "strip", "swapcase", "title", "translate", "upper",
    "zfill",
];

/// 宽度上限：更大的宽度会分配巨大的字符串，不支持。
const MAX_WIDTH: usize = 1 << 20;

/// U+0080 以上不可打印的码位区间（Unicode 15.0；转换成带引号的文本时会转义它们）。
const NONPRINTABLE: [(u32, u32); 711] = [
    (0x80, 0xa0), (0xad, 0xad), (0x378, 0x379), (0x380, 0x383), (0x38b, 0x38b), (0x38d, 0x38d), (0x3a2, 0x3a2), (0x530, 0x530),
    (0x557, 0x558), (0x58b, 0x58c), (0x590, 0x590), (0x5c8, 0x5cf), (0x5eb, 0x5ee), (0x5f5, 0x605), (0x61c, 0x61c),
    (0x6dd, 0x6dd), (0x70e, 0x70f), (0x74b, 0x74c), (0x7b2, 0x7bf), (0x7fb, 0x7fc), (0x82e, 0x82f), (0x83f, 0x83f),
    (0x85c, 0x85d), (0x85f, 0x85f), (0x86b, 0x86f), (0x88f, 0x897), (0x8e2, 0x8e2), (0x984, 0x984), (0x98d, 0x98e),
    (0x991, 0x992), (0x9a9, 0x9a9), (0x9b1, 0x9b1), (0x9b3, 0x9b5), (0x9ba, 0x9bb), (0x9c5, 0x9c6), (0x9c9, 0x9ca),
    (0x9cf, 0x9d6), (0x9d8, 0x9db), (0x9de, 0x9de), (0x9e4, 0x9e5), (0x9ff, 0xa00), (0xa04, 0xa04), (0xa0b, 0xa0e),
    (0xa11, 0xa12), (0xa29, 0xa29), (0xa31, 0xa31), (0xa34, 0xa34), (0xa37, 0xa37), (0xa3a, 0xa3b), (0xa3d, 0xa3d),
    (0xa43, 0xa46), (0xa49, 0xa4a), (0xa4e, 0xa50), (0xa52, 0xa58), (0xa5d, 0xa5d), (0xa5f, 0xa65), (0xa77, 0xa80),
    (0xa84, 0xa84), (0xa8e, 0xa8e), (0xa92, 0xa92), (0xaa9, 0xaa9), (0xab1, 0xab1), (0xab4, 0xab4), (0xaba, 0xabb),
    (0xac6, 0xac6), (0xaca, 0xaca), (0xace, 0xacf), (0xad1, 0xadf), (0xae4, 0xae5), (0xaf2, 0xaf8), (0xb00, 0xb00),
    (0xb04, 0xb04), (0xb0d, 0xb0e), (0xb11, 0xb12), (0xb29, 0xb29), (0xb31, 0xb31), (0xb34, 0xb34), (0xb3a, 0xb3b),
    (0xb45, 0xb46), (0xb49, 0xb4a), (0xb4e, 0xb54), (0xb58, 0xb5b), (0xb5e, 0xb5e), (0xb64, 0xb65), (0xb78, 0xb81),
    (0xb84, 0xb84), (0xb8b, 0xb8d), (0xb91, 0xb91), (0xb96, 0xb98), (0xb9b, 0xb9b), (0xb9d, 0xb9d), (0xba0, 0xba2),
    (0xba5, 0xba7), (0xbab, 0xbad), (0xbba, 0xbbd), (0xbc3, 0xbc5), (0xbc9, 0xbc9), (0xbce, 0xbcf), (0xbd1, 0xbd6),
    (0xbd8, 0xbe5), (0xbfb, 0xbff), (0xc0d, 0xc0d), (0xc11, 0xc11), (0xc29, 0xc29), (0xc3a, 0xc3b), (0xc45, 0xc45),
    (0xc49, 0xc49), (0xc4e, 0xc54), (0xc57, 0xc57), (0xc5b, 0xc5c), (0xc5e, 0xc5f), (0xc64, 0xc65), (0xc70, 0xc76),
    (0xc8d, 0xc8d), (0xc91, 0xc91), (0xca9, 0xca9), (0xcb4, 0xcb4), (0xcba, 0xcbb), (0xcc5, 0xcc5), (0xcc9, 0xcc9),
    (0xcce, 0xcd4), (0xcd7, 0xcdc), (0xcdf, 0xcdf), (0xce4, 0xce5), (0xcf0, 0xcf0), (0xcf4, 0xcff), (0xd0d, 0xd0d),
    (0xd11, 0xd11), (0xd45, 0xd45), (0xd49, 0xd49), (0xd50, 0xd53), (0xd64, 0xd65), (0xd80, 0xd80), (0xd84, 0xd84),
    (0xd97, 0xd99), (0xdb2, 0xdb2), (0xdbc, 0xdbc), (0xdbe, 0xdbf), (0xdc7, 0xdc9), (0xdcb, 0xdce), (0xdd5, 0xdd5),
    (0xdd7, 0xdd7), (0xde0, 0xde5), (0xdf0, 0xdf1), (0xdf5, 0xe00), (0xe3b, 0xe3e), (0xe5c, 0xe80), (0xe83, 0xe83),
    (0xe85, 0xe85), (0xe8b, 0xe8b), (0xea4, 0xea4), (0xea6, 0xea6), (0xebe, 0xebf), (0xec5, 0xec5), (0xec7, 0xec7),
    (0xecf, 0xecf), (0xeda, 0xedb), (0xee0, 0xeff), (0xf48, 0xf48), (0xf6d, 0xf70), (0xf98, 0xf98), (0xfbd, 0xfbd),
    (0xfcd, 0xfcd), (0xfdb, 0xfff), (0x10c6, 0x10c6), (0x10c8, 0x10cc), (0x10ce, 0x10cf), (0x1249, 0x1249), (0x124e, 0x124f),
    (0x1257, 0x1257), (0x1259, 0x1259), (0x125e, 0x125f), (0x1289, 0x1289), (0x128e, 0x128f), (0x12b1, 0x12b1), (0x12b6, 0x12b7),
    (0x12bf, 0x12bf), (0x12c1, 0x12c1), (0x12c6, 0x12c7), (0x12d7, 0x12d7), (0x1311, 0x1311), (0x1316, 0x1317), (0x135b, 0x135c),
    (0x137d, 0x137f), (0x139a, 0x139f), (0x13f6, 0x13f7), (0x13fe, 0x13ff), (0x1680, 0x1680), (0x169d, 0x169f), (0x16f9, 0x16ff),
    (0x1716, 0x171e), (0x1737, 0x173f), (0x1754, 0x175f), (0x176d, 0x176d), (0x1771, 0x1771), (0x1774, 0x177f), (0x17de, 0x17df),
    (0x17ea, 0x17ef), (0x17fa, 0x17ff), (0x180e, 0x180e), (0x181a, 0x181f), (0x1879, 0x187f), (0x18ab, 0x18af), (0x18f6, 0x18ff),
    (0x191f, 0x191f), (0x192c, 0x192f), (0x193c, 0x193f), (0x1941, 0x1943), (0x196e, 0x196f), (0x1975, 0x197f), (0x19ac, 0x19af),
    (0x19ca, 0x19cf), (0x19db, 0x19dd), (0x1a1c, 0x1a1d), (0x1a5f, 0x1a5f), (0x1a7d, 0x1a7e), (0x1a8a, 0x1a8f), (0x1a9a, 0x1a9f),
    (0x1aae, 0x1aaf), (0x1acf, 0x1aff), (0x1b4d, 0x1b4f), (0x1b7f, 0x1b7f), (0x1bf4, 0x1bfb), (0x1c38, 0x1c3a), (0x1c4a, 0x1c4c),
    (0x1c89, 0x1c8f), (0x1cbb, 0x1cbc), (0x1cc8, 0x1ccf), (0x1cfb, 0x1cff), (0x1f16, 0x1f17), (0x1f1e, 0x1f1f), (0x1f46, 0x1f47),
    (0x1f4e, 0x1f4f), (0x1f58, 0x1f58), (0x1f5a, 0x1f5a), (0x1f5c, 0x1f5c), (0x1f5e, 0x1f5e), (0x1f7e, 0x1f7f), (0x1fb5, 0x1fb5),
    (0x1fc5, 0x1fc5), (0x1fd4, 0x1fd5), (0x1fdc, 0x1fdc), (0x1ff0, 0x1ff1), (0x1ff5, 0x1ff5), (0x1fff, 0x200f), (0x2028, 0x202f),
    (0x205f, 0x206f), (0x2072, 0x2073), (0x208f, 0x208f), (0x209d, 0x209f), (0x20c1, 0x20cf), (0x20f1, 0x20ff), (0x218c, 0x218f),
    (0x2427, 0x243f), (0x244b, 0x245f), (0x2b74, 0x2b75), (0x2b96, 0x2b96), (0x2cf4, 0x2cf8), (0x2d26, 0x2d26), (0x2d28, 0x2d2c),
    (0x2d2e, 0x2d2f), (0x2d68, 0x2d6e), (0x2d71, 0x2d7e), (0x2d97, 0x2d9f), (0x2da7, 0x2da7), (0x2daf, 0x2daf), (0x2db7, 0x2db7),
    (0x2dbf, 0x2dbf), (0x2dc7, 0x2dc7), (0x2dcf, 0x2dcf), (0x2dd7, 0x2dd7), (0x2ddf, 0x2ddf), (0x2e5e, 0x2e7f), (0x2e9a, 0x2e9a),
    (0x2ef4, 0x2eff), (0x2fd6, 0x2fef), (0x2ffc, 0x3000), (0x3040, 0x3040), (0x3097, 0x3098), (0x3100, 0x3104), (0x3130, 0x3130),
    (0x318f, 0x318f), (0x31e4, 0x31ef), (0x321f, 0x321f), (0xa48d, 0xa48f), (0xa4c7, 0xa4cf), (0xa62c, 0xa63f), (0xa6f8, 0xa6ff),
    (0xa7cb, 0xa7cf), (0xa7d2, 0xa7d2), (0xa7d4, 0xa7d4), (0xa7da, 0xa7f1), (0xa82d, 0xa82f), (0xa83a, 0xa83f), (0xa878, 0xa87f),
    (0xa8c6, 0xa8cd), (0xa8da, 0xa8df), (0xa954, 0xa95e), (0xa97d, 0xa97f), (0xa9ce, 0xa9ce), (0xa9da, 0xa9dd), (0xa9ff, 0xa9ff),
    (0xaa37, 0xaa3f), (0xaa4e, 0xaa4f), (0xaa5a, 0xaa5b), (0xaac3, 0xaada), (0xaaf7, 0xab00), (0xab07, 0xab08), (0xab0f, 0xab10),
    (0xab17, 0xab1f), (0xab27, 0xab27), (0xab2f, 0xab2f), (0xab6c, 0xab6f), (0xabee, 0xabef), (0xabfa, 0xabff), (0xd7a4, 0xd7af),
    (0xd7c7, 0xd7ca), (0xd7fc, 0xf8ff), (0xfa6e, 0xfa6f), (0xfada, 0xfaff), (0xfb07, 0xfb12), (0xfb18, 0xfb1c), (0xfb37, 0xfb37),
    (0xfb3d, 0xfb3d), (0xfb3f, 0xfb3f), (0xfb42, 0xfb42), (0xfb45, 0xfb45), (0xfbc3, 0xfbd2), (0xfd90, 0xfd91), (0xfdc8, 0xfdce),
    (0xfdd0, 0xfdef), (0xfe1a, 0xfe1f), (0xfe53, 0xfe53), (0xfe67, 0xfe67), (0xfe6c, 0xfe6f), (0xfe75, 0xfe75), (0xfefd, 0xff00),
    (0xffbf, 0xffc1), (0xffc8, 0xffc9), (0xffd0, 0xffd1), (0xffd8, 0xffd9), (0xffdd, 0xffdf), (0xffe7, 0xffe7), (0xffef, 0xfffb),
    (0xfffe, 0xffff), (0x1000c, 0x1000c), (0x10027, 0x10027), (0x1003b, 0x1003b), (0x1003e, 0x1003e), (0x1004e, 0x1004f),
    (0x1005e, 0x1007f), (0x100fb, 0x100ff), (0x10103, 0x10106), (0x10134, 0x10136), (0x1018f, 0x1018f), (0x1019d, 0x1019f),
    (0x101a1, 0x101cf), (0x101fe, 0x1027f), (0x1029d, 0x1029f), (0x102d1, 0x102df), (0x102fc, 0x102ff), (0x10324, 0x1032c),
    (0x1034b, 0x1034f), (0x1037b, 0x1037f), (0x1039e, 0x1039e), (0x103c4, 0x103c7), (0x103d6, 0x103ff), (0x1049e, 0x1049f),
    (0x104aa, 0x104af), (0x104d4, 0x104d7), (0x104fc, 0x104ff), (0x10528, 0x1052f), (0x10564, 0x1056e), (0x1057b, 0x1057b),
    (0x1058b, 0x1058b), (0x10593, 0x10593), (0x10596, 0x10596), (0x105a2, 0x105a2), (0x105b2, 0x105b2), (0x105ba, 0x105ba),
    (0x105bd, 0x105ff), (0x10737, 0x1073f), (0x10756, 0x1075f), (0x10768, 0x1077f), (0x10786, 0x10786), (0x107b1, 0x107b1),
    (0x107bb, 0x107ff), (0x10806, 0x10807), (0x10809, 0x10809), (0x10836, 0x10836), (0x10839, 0x1083b), (0x1083d, 0x1083e),
    (0x10856, 0x10856), (0x1089f, 0x108a6), (0x108b0, 0x108df), (0x108f3, 0x108f3), (0x108f6, 0x108fa), (0x1091c, 0x1091e),
    (0x1093a, 0x1093e), (0x10940, 0x1097f), (0x109b8, 0x109bb), (0x109d0, 0x109d1), (0x10a04, 0x10a04), (0x10a07, 0x10a0b),
    (0x10a14, 0x10a14), (0x10a18, 0x10a18), (0x10a36, 0x10a37), (0x10a3b, 0x10a3e), (0x10a49, 0x10a4f), (0x10a59, 0x10a5f),
    (0x10aa0, 0x10abf), (0x10ae7, 0x10aea), (0x10af7, 0x10aff), (0x10b36, 0x10b38), (0x10b56, 0x10b57), (0x10b73, 0x10b77),
    (0x10b92, 0x10b98), (0x10b9d, 0x10ba8), (0x10bb0, 0x10bff), (0x10c49, 0x10c7f), (0x10cb3, 0x10cbf), (0x10cf3, 0x10cf9),
    (0x10d28, 0x10d2f), (0x10d3a, 0x10e5f), (0x10e7f, 0x10e7f), (0x10eaa, 0x10eaa), (0x10eae, 0x10eaf), (0x10eb2, 0x10efc),
    (0x10f28, 0x10f2f), (0x10f5a, 0x10f6f), (0x10f8a, 0x10faf), (0x10fcc, 0x10fdf), (0x10ff7, 0x10fff), (0x1104e, 0x11051),
    (0x11076, 0x1107e), (0x110bd, 0x110bd), (0x110c3, 0x110cf), (0x110e9, 0x110ef), (0x110fa, 0x110ff), (0x11135, 0x11135),
    (0x11148, 0x1114f), (0x11177, 0x1117f), (0x111e0, 0x111e0), (0x111f5, 0x111ff), (0x11212, 0x11212), (0x11242, 0x1127f),
    (0x11287, 0x11287), (0x11289, 0x11289), (0x1128e, 0x1128e), (0x1129e, 0x1129e), (0x112aa, 0x112af), (0x112eb, 0x112ef),
    (0x112fa, 0x112ff), (0x11304, 0x11304), (0x1130d, 0x1130e), (0x11311, 0x11312), (0x11329, 0x11329), (0x11331, 0x11331),
    (0x11334, 0x11334), (0x1133a, 0x1133a), (0x11345, 0x11346), (0x11349, 0x1134a), (0x1134e, 0x1134f), (0x11351, 0x11356),
    (0x11358, 0x1135c), (0x11364, 0x11365), (0x1136d, 0x1136f), (0x11375, 0x113ff), (0x1145c, 0x1145c), (0x11462, 0x1147f),
    (0x114c8, 0x114cf), (0x114da, 0x1157f), (0x115b6, 0x115b7), (0x115de, 0x115ff), (0x11645, 0x1164f), (0x1165a, 0x1165f),
    (0x1166d, 0x1167f), (0x116ba, 0x116bf), (0x116ca, 0x116ff), (0x1171b, 0x1171c), (0x1172c, 0x1172f), (0x11747, 0x117ff),
    (0x1183c, 0x1189f), (0x118f3, 0x118fe), (0x11907, 0x11908), (0x1190a, 0x1190b), (0x11914, 0x11914), (0x11917, 0x11917),
    (0x11936, 0x11936), (0x11939, 0x1193a), (0x11947, 0x1194f), (0x1195a, 0x1199f), (0x119a8, 0x119a9), (0x119d8, 0x119d9),
    (0x119e5, 0x119ff), (0x11a48, 0x11a4f), (0x11aa3, 0x11aaf), (0x11af9, 0x11aff), (0x11b0a, 0x11bff), (0x11c09, 0x11c09),
    (0x11c37, 0x11c37), (0x11c46, 0x11c4f), (0x11c6d, 0x11c6f), (0x11c90, 0x11c91), (0x11ca8, 0x11ca8), (0x11cb7, 0x11cff),
    (0x11d07, 0x11d07), (0x11d0a, 0x11d0a), (0x11d37, 0x11d39), (0x11d3b, 0x11d3b), (0x11d3e, 0x11d3e), (0x11d48, 0x11d4f),
    (0x11d5a, 0x11d5f), (0x11d66, 0x11d66), (0x11d69, 0x11d69), (0x11d8f, 0x11d8f), (0x11d92, 0x11d92), (0x11d99, 0x11d9f),
    (0x11daa, 0x11edf), (0x11ef9, 0x11eff), (0x11f11, 0x11f11), (0x11f3b, 0x11f3d), (0x11f5a, 0x11faf), (0x11fb1, 0x11fbf),
    (0x11ff2, 0x11ffe), (0x1239a, 0x123ff), (0x1246f, 0x1246f), (0x12475, 0x1247f), (0x12544, 0x12f8f), (0x12ff3, 0x12fff),
    (0x13430, 0x1343f), (0x13456, 0x143ff), (0x14647, 0x167ff), (0x16a39, 0x16a3f), (0x16a5f, 0x16a5f), (0x16a6a, 0x16a6d),
    (0x16abf, 0x16abf), (0x16aca, 0x16acf), (0x16aee, 0x16aef), (0x16af6, 0x16aff), (0x16b46, 0x16b4f), (0x16b5a, 0x16b5a),
    (0x16b62, 0x16b62), (0x16b78, 0x16b7c), (0x16b90, 0x16e3f), (0x16e9b, 0x16eff), (0x16f4b, 0x16f4e), (0x16f88, 0x16f8e),
    (0x16fa0, 0x16fdf), (0x16fe5, 0x16fef), (0x16ff2, 0x16fff), (0x187f8, 0x187ff), (0x18cd6, 0x18cff), (0x18d09, 0x1afef),
    (0x1aff4, 0x1aff4), (0x1affc, 0x1affc), (0x1afff, 0x1afff), (0x1b123, 0x1b131), (0x1b133, 0x1b14f), (0x1b153, 0x1b154),
    (0x1b156, 0x1b163), (0x1b168, 0x1b16f), (0x1b2fc, 0x1bbff), (0x1bc6b, 0x1bc6f), (0x1bc7d, 0x1bc7f), (0x1bc89, 0x1bc8f),
    (0x1bc9a, 0x1bc9b), (0x1bca0, 0x1ceff), (0x1cf2e, 0x1cf2f), (0x1cf47, 0x1cf4f), (0x1cfc4, 0x1cfff), (0x1d0f6, 0x1d0ff),
    (0x1d127, 0x1d128), (0x1d173, 0x1d17a), (0x1d1eb, 0x1d1ff), (0x1d246, 0x1d2bf), (0x1d2d4, 0x1d2df), (0x1d2f4, 0x1d2ff),
    (0x1d357, 0x1d35f), (0x1d379, 0x1d3ff), (0x1d455, 0x1d455), (0x1d49d, 0x1d49d), (0x1d4a0, 0x1d4a1), (0x1d4a3, 0x1d4a4),
    (0x1d4a7, 0x1d4a8), (0x1d4ad, 0x1d4ad), (0x1d4ba, 0x1d4ba), (0x1d4bc, 0x1d4bc), (0x1d4c4, 0x1d4c4), (0x1d506, 0x1d506),
    (0x1d50b, 0x1d50c), (0x1d515, 0x1d515), (0x1d51d, 0x1d51d), (0x1d53a, 0x1d53a), (0x1d53f, 0x1d53f), (0x1d545, 0x1d545),
    (0x1d547, 0x1d549), (0x1d551, 0x1d551), (0x1d6a6, 0x1d6a7), (0x1d7cc, 0x1d7cd), (0x1da8c, 0x1da9a), (0x1daa0, 0x1daa0),
    (0x1dab0, 0x1deff), (0x1df1f, 0x1df24), (0x1df2b, 0x1dfff), (0x1e007, 0x1e007), (0x1e019, 0x1e01a), (0x1e022, 0x1e022),
    (0x1e025, 0x1e025), (0x1e02b, 0x1e02f), (0x1e06e, 0x1e08e), (0x1e090, 0x1e0ff), (0x1e12d, 0x1e12f), (0x1e13e, 0x1e13f),
    (0x1e14a, 0x1e14d), (0x1e150, 0x1e28f), (0x1e2af, 0x1e2bf), (0x1e2fa, 0x1e2fe), (0x1e300, 0x1e4cf), (0x1e4fa, 0x1e7df),
    (0x1e7e7, 0x1e7e7), (0x1e7ec, 0x1e7ec), (0x1e7ef, 0x1e7ef), (0x1e7ff, 0x1e7ff), (0x1e8c5, 0x1e8c6), (0x1e8d7, 0x1e8ff),
    (0x1e94c, 0x1e94f), (0x1e95a, 0x1e95d), (0x1e960, 0x1ec70), (0x1ecb5, 0x1ed00), (0x1ed3e, 0x1edff), (0x1ee04, 0x1ee04),
    (0x1ee20, 0x1ee20), (0x1ee23, 0x1ee23), (0x1ee25, 0x1ee26), (0x1ee28, 0x1ee28), (0x1ee33, 0x1ee33), (0x1ee38, 0x1ee38),
    (0x1ee3a, 0x1ee3a), (0x1ee3c, 0x1ee41), (0x1ee43, 0x1ee46), (0x1ee48, 0x1ee48), (0x1ee4a, 0x1ee4a), (0x1ee4c, 0x1ee4c),
    (0x1ee50, 0x1ee50), (0x1ee53, 0x1ee53), (0x1ee55, 0x1ee56), (0x1ee58, 0x1ee58), (0x1ee5a, 0x1ee5a), (0x1ee5c, 0x1ee5c),
    (0x1ee5e, 0x1ee5e), (0x1ee60, 0x1ee60), (0x1ee63, 0x1ee63), (0x1ee65, 0x1ee66), (0x1ee6b, 0x1ee6b), (0x1ee73, 0x1ee73),
    (0x1ee78, 0x1ee78), (0x1ee7d, 0x1ee7d), (0x1ee7f, 0x1ee7f), (0x1ee8a, 0x1ee8a), (0x1ee9c, 0x1eea0), (0x1eea4, 0x1eea4),
    (0x1eeaa, 0x1eeaa), (0x1eebc, 0x1eeef), (0x1eef2, 0x1efff), (0x1f02c, 0x1f02f), (0x1f094, 0x1f09f), (0x1f0af, 0x1f0b0),
    (0x1f0c0, 0x1f0c0), (0x1f0d0, 0x1f0d0), (0x1f0f6, 0x1f0ff), (0x1f1ae, 0x1f1e5), (0x1f203, 0x1f20f), (0x1f23c, 0x1f23f),
    (0x1f249, 0x1f24f), (0x1f252, 0x1f25f), (0x1f266, 0x1f2ff), (0x1f6d8, 0x1f6db), (0x1f6ed, 0x1f6ef), (0x1f6fd, 0x1f6ff),
    (0x1f777, 0x1f77a), (0x1f7da, 0x1f7df), (0x1f7ec, 0x1f7ef), (0x1f7f1, 0x1f7ff), (0x1f80c, 0x1f80f), (0x1f848, 0x1f84f),
    (0x1f85a, 0x1f85f), (0x1f888, 0x1f88f), (0x1f8ae, 0x1f8af), (0x1f8b2, 0x1f8ff), (0x1fa54, 0x1fa5f), (0x1fa6e, 0x1fa6f),
    (0x1fa7d, 0x1fa7f), (0x1fa89, 0x1fa8f), (0x1fabe, 0x1fabe), (0x1fac6, 0x1facd), (0x1fadc, 0x1fadf), (0x1fae9, 0x1faef),
    (0x1faf9, 0x1faff), (0x1fb93, 0x1fb93), (0x1fbcb, 0x1fbef), (0x1fbfa, 0x1ffff), (0x2a6e0, 0x2a6ff), (0x2b73a, 0x2b73f),
    (0x2b81e, 0x2b81f), (0x2cea2, 0x2ceaf), (0x2ebe1, 0x2f7ff), (0x2fa1e, 0x2ffff), (0x3134b, 0x3134f), (0x323b0, 0xe00ff),
    (0xe01f0, 0x10ffff),
];

/// 字符是否可打印。
fn printable(c: char) -> bool {
    let code = c as u32;
    if code < 0x80 {
        return (0x20..0x7f).contains(&code);
    }
    NONPRINTABLE.binary_search_by(|(a, b)| if code < *a { std::cmp::Ordering::Greater } else if code > *b { std::cmp::Ordering::Less } else { std::cmp::Ordering::Equal }).is_err()
}

/// Py_UNICODE_TODECIMAL：任意 Unicode 十进制数字（Nd）的值。
fn decimal(c: char) -> Option<u32> {
    crate::args::py_decimal(c)
}

/// text.format_map(values)，lookup 返回 None 时按 `_Vars.__missing__` 取 `{名字}`。
pub fn format_map(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, FmtError> {
    let chars: Vec<char> = text.chars().collect();
    build(&chars, lookup, 2)
}

/// get_integer：全是十进制数字时返回 Some(值)；有非数字字符返回 None；溢出时报错。
fn get_integer(s: &[char]) -> Result<Option<usize>, FmtError> {
    if s.is_empty() {
        return Ok(None);
    }
    let mut acc: u64 = 0;
    for c in s {
        let Some(d) = decimal(*c) else { return Ok(None) };
        if acc > (i64::MAX as u64 - d as u64) / 10 {
            return Err(value_error("Too many decimal digits in format string"));
        }
        acc = acc * 10 + d as u64;
    }
    Ok(Some(acc as usize))
}

struct Field {
    name: Vec<char>,
    conversion: Option<char>,
    spec: Vec<char>,
    expand: bool,
}

/// 从 `{` 之后开始解析一个替换字段，返回字段与 `}` 之后的位置。
fn parse_field(s: &[char], mut i: usize) -> Result<(Field, usize), FmtError> {
    let start = i;
    let mut stop = None;
    while i < s.len() {
        let c = s[i];
        i += 1;
        match c {
            '[' => {
                while i < s.len() && s[i] != ']' {
                    i += 1;
                }
            }
            '{' => return Err(value_error("unexpected '{' in field name")),
            '}' | ':' | '!' => {
                stop = Some(c);
                break;
            }
            _ => {}
        }
    }
    let Some(stop) = stop else { return Err(value_error("expected '}' before end of string")) };
    let name = s[start..i - 1].to_vec();
    let mut field = Field { name, conversion: None, spec: vec![], expand: false };
    if stop == '}' {
        return Ok((field, i));
    }
    if stop == '!' {
        if i >= s.len() {
            return Err(value_error("end of string while looking for conversion specifier"));
        }
        field.conversion = Some(s[i]);
        i += 1;
        if i < s.len() {
            let c = s[i];
            i += 1;
            if c == '}' {
                return Ok((field, i));
            }
            if c != ':' {
                return Err(value_error("expected ':' after conversion specifier"));
            }
        }
    }
    let spec_start = i;
    let mut count = 1;
    while i < s.len() {
        let c = s[i];
        i += 1;
        if c == '{' {
            field.expand = true;
            count += 1;
        } else if c == '}' {
            count -= 1;
            if count == 0 {
                field.spec = s[spec_start..i - 1].to_vec();
                return Ok((field, i));
            }
        }
    }
    Err(value_error("unmatched '{' in format spec"))
}

fn build(s: &[char], lookup: &dyn Fn(&str) -> Option<String>, depth: i32) -> Result<String, FmtError> {
    if depth <= 0 {
        return Err(value_error("Max string recursion exceeded"));
    }
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        let start = i;
        let mut c = '\0';
        let mut markup = false;
        while i < s.len() {
            c = s[i];
            i += 1;
            if c == '{' || c == '}' {
                markup = true;
                break;
            }
        }
        let at_end = i >= s.len();
        let mut lit_end = i;
        if markup {
            if c == '}' && (at_end || s[i] != '}') {
                return Err(value_error("Single '}' encountered in format string"));
            }
            if at_end && c == '{' {
                return Err(value_error("Single '{' encountered in format string"));
            }
            if s[i] == c {
                i += 1;
                markup = false;
            } else {
                lit_end -= 1;
            }
        }
        out.extend(&s[start..lit_end]);
        if !markup {
            continue;
        }
        let (field, next) = parse_field(s, i)?;
        i = next;
        out.push_str(&render(&field, lookup, depth)?);
    }
    Ok(out)
}

fn render(field: &Field, lookup: &dyn Fn(&str) -> Option<String>, depth: i32) -> Result<String, FmtError> {
    let name = &field.name;
    let first_len = name.iter().position(|c| *c == '.' || *c == '[').unwrap_or(name.len());
    let first = &name[..first_len];
    if first.is_empty() || get_integer(first)?.is_some() {
        return Err(value_error("Format string contains positional fields"));
    }
    let key: String = first.iter().collect();
    let mut obj = lookup(&key).unwrap_or_else(|| format!("{{{key}}}"));
    // `{名字.__class__}` 取到 str 类型本身（显示为 <class 'str'>）。
    let mut is_type = false;
    let mut i = first_len;
    while i < name.len() {
        let c = name[i];
        i += 1;
        match c {
            '.' => {
                let st = i;
                while i < name.len() && name[i] != '.' && name[i] != '[' {
                    i += 1;
                }
                if st == i {
                    return Err(value_error("Empty attribute in format string"));
                }
                let attr: String = name[st..i].iter().collect();
                if is_type {
                    return Err(FmtError::Unsupported(format!("在 str 类型上取属性 {attr}")));
                }
                if attr == "__class__" {
                    obj = "<class 'str'>".into();
                    is_type = true;
                    continue;
                }
                if STR_ATTRS.contains(&attr.as_str()) {
                    return Err(FmtError::Unsupported(format!("取用了 str 的内部属性或方法 {attr}，模板里不能用")));
                }
                return Err(FmtError::Py("AttributeError", format!("'str' object has no attribute '{attr}'")));
            }
            '[' => {
                let st = i;
                while i < name.len() && name[i] != ']' {
                    i += 1;
                }
                if i >= name.len() {
                    return Err(value_error("Missing ']' in format string"));
                }
                let item = &name[st..i];
                i += 1;
                if is_type {
                    return Err(FmtError::Unsupported("对 str 类型取下标".into()));
                }
                if item.is_empty() {
                    return Err(value_error("Empty attribute in format string"));
                }
                match get_integer(item)? {
                    Some(idx) => match obj.chars().nth(idx) {
                        Some(ch) => obj = ch.to_string(),
                        None => return Err(FmtError::Py("IndexError", "string index out of range".into())),
                    },
                    None => return Err(FmtError::Py("TypeError", "string indices must be integers, not 'str'".into())),
                }
            }
            _ => return Err(value_error("Only '.' or '[' may follow ']' in format field specifier")),
        }
    }
    if let Some(conv) = field.conversion {
        obj = match conv {
            's' => obj,
            // 两种转换的结果都是字符串类型。
            'r' | 'a' if is_type => obj,
            'r' => repr(&obj, false)?,
            'a' => repr(&obj, true)?,
            c if (c as u32) > 32 && (c as u32) < 128 => return Err(value_error(&format!("Unknown conversion specifier {c}"))),
            c => return Err(value_error(&format!("Unknown conversion specifier \\x{:x}", c as u32))),
        };
    }
    let spec: Vec<char> = if field.expand { build(&field.spec, lookup, depth - 1)?.chars().collect() } else { field.spec.clone() };
    if spec.is_empty() {
        return Ok(obj);
    }
    if is_type && field.conversion.is_none() {
        return Err(FmtError::Py("TypeError", "unsupported format string passed to type.__format__".into()));
    }
    format_str(&obj, &spec)
}

/// `!r` 与 `!a` 转换得到的带引号文本。
fn repr(s: &str, ascii: bool) -> Result<String, FmtError> {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in s.chars() {
        let code = c as u32;
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            _ if code < 0x20 || code == 0x7f => out.push_str(&format!("\\x{code:02x}")),
            _ if code < 0x7f => out.push(c),
            _ if ascii || !printable(c) => {
                if code < 0x100 {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code < 0x10000 {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
            _ => out.push(c),
        }
    }
    out.push(quote);
    Ok(out)
}

fn code_text(c: char) -> String {
    if (c as u32) > 32 && (c as u32) < 128 { c.to_string() } else { format!("\\x{:x}", c as u32) }
}

/// 按格式说明（填充、对齐、宽度、精度）排版字符串。
fn format_str(obj: &str, spec: &[char]) -> Result<String, FmtError> {
    let is_align = |c: char| matches!(c, '<' | '>' | '=' | '^');
    let end = spec.len();
    let mut pos = 0;
    let mut fill = ' ';
    let mut align = '<';
    let mut fill_specified = false;
    if end >= 2 && is_align(spec[1]) {
        align = spec[1];
        fill = spec[0];
        fill_specified = true;
        pos = 2;
    } else if end >= 1 && is_align(spec[0]) {
        align = spec[0];
        pos = 1;
    }
    let mut sign = None;
    if pos < end && matches!(spec[pos], '+' | '-' | ' ') {
        sign = Some(spec[pos]);
        pos += 1;
    }
    let mut no_neg_0 = false;
    if pos < end && spec[pos] == 'z' {
        no_neg_0 = true;
        pos += 1;
    }
    let mut alternate = false;
    if pos < end && spec[pos] == '#' {
        alternate = true;
        pos += 1;
    }
    if !fill_specified && pos < end && spec[pos] == '0' {
        fill = '0';
        pos += 1;
    }
    let digits = |pos: &mut usize| -> Result<Option<usize>, FmtError> {
        let st = *pos;
        while *pos < end && decimal(spec[*pos]).is_some() {
            *pos += 1;
        }
        if st == *pos { Ok(None) } else { get_integer(&spec[st..*pos]) }
    };
    let width = digits(&mut pos)?;
    let mut separator = None;
    if pos < end && spec[pos] == ',' {
        separator = Some(',');
        pos += 1;
    }
    if pos < end && spec[pos] == '_' {
        if separator.is_some() {
            return Err(value_error("Cannot specify both ',' and '_'."));
        }
        separator = Some('_');
        pos += 1;
    }
    if pos < end && spec[pos] == ',' && separator == Some('_') {
        return Err(value_error("Cannot specify both ',' and '_'."));
    }
    let mut precision = None;
    if pos < end && spec[pos] == '.' {
        pos += 1;
        precision = digits(&mut pos)?;
        if precision.is_none() {
            return Err(value_error("Format specifier missing precision"));
        }
    }
    if end - pos > 1 {
        let whole: String = spec.iter().collect();
        return Err(value_error(&format!("Invalid format specifier '{whole}' for object of type 'str'")));
    }
    let kind = if end - pos == 1 { spec[pos] } else { 's' };
    if let Some(sep) = separator {
        let allowed = match kind {
            'd' | 'e' | 'f' | 'g' | 'E' | 'G' | '%' | 'F' => true,
            'b' | 'o' | 'x' | 'X' => sep == '_',
            _ => false,
        };
        if !allowed {
            return Err(value_error(&format!("Cannot specify '{sep}' with '{}'.", code_text(kind))));
        }
    }
    if kind != 's' {
        return Err(value_error(&format!("Unknown format code '{}' for object of type 'str'", code_text(kind))));
    }
    match sign {
        Some(' ') => return Err(value_error("Space not allowed in string format specifier")),
        Some(_) => return Err(value_error("Sign not allowed in string format specifier")),
        None => {}
    }
    if no_neg_0 {
        return Err(value_error("Negative zero coercion (z) not allowed in string format specifier"));
    }
    if alternate {
        return Err(value_error("Alternate form (#) not allowed in string format specifier"));
    }
    if align == '=' {
        return Err(value_error("'=' alignment not allowed in string format specifier"));
    }
    let mut chars: Vec<char> = obj.chars().collect();
    if let Some(p) = precision {
        chars.truncate(p);
    }
    let len = chars.len();
    let width = width.unwrap_or(0);
    if width > MAX_WIDTH {
        return Err(FmtError::Unsupported(format!("格式说明的宽度 {width} 超过 {MAX_WIDTH}")));
    }
    if width <= len {
        return Ok(chars.into_iter().collect());
    }
    let total = width - len;
    let left = match align {
        '>' => total,
        '^' => total / 2,
        _ => 0,
    };
    let fill_text = |n: usize| std::iter::repeat_n(fill, n).collect::<String>();
    Ok(format!("{}{}{}", fill_text(left), chars.into_iter().collect::<String>(), fill_text(total - left)))
}

/// 6 位有效数字的紧凑写法（`%g`）。
pub fn format_g(value: f64) -> String {
    if value.is_nan() {
        return "nan".into();
    }
    if value.is_infinite() {
        return if value > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if value == 0.0 {
        return if value.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    let sci = format!("{value:.5e}");
    let (mantissa, exp) = sci.split_once('e').unwrap();
    let exp: i32 = exp.parse().unwrap();
    let trim = |s: String| -> String {
        if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s }
    };
    if (-4..6).contains(&exp) {
        trim(format!("{value:.*}", (5 - exp) as usize))
    } else {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa.to_string()), exp.abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(text: &str) -> String {
        let lookup = |k: &str| match k {
            "a" => Some("ab".to_string()),
            "b" => Some("中文x".to_string()),
            "z" => Some("\u{200b}\u{a0}é".to_string()),
            _ => None,
        };
        match format_map(text, &lookup) {
            Ok(s) => s,
            Err(FmtError::Unsupported(_)) => "<unsupported>".into(),
            Err(FmtError::Py(kind, msg)) => format!("{kind}: {msg}"),
        }
    }

    #[test]
    fn samples() {
        assert_eq!(fmt("{a}{{a}}{q}${HOME}"), "ab{a}{q}${HOME}");
        assert_eq!(fmt("{a:05}"), "ab000");
        assert_eq!(fmt("{b:^9.2}"), "   中文    ");
        assert_eq!(fmt("{q!r:>8}"), "   '{q}'");
        assert_eq!(fmt("{b!a}"), "'\\u4e2d\\u6587x'");
        assert_eq!(fmt("{a.upper}"), "<unsupported>");
        assert_eq!(fmt("{a.__class__}|{a.__class__!r:>15}"), "<class 'str'>|  <class 'str'>");
        assert_eq!(fmt("{a.__class__:>5}"), "TypeError: unsupported format string passed to type.__format__");
        assert_eq!(fmt("{a:٥}|{a[٠]}"), "ab   |a");
        assert_eq!(fmt("{q!r}{b!r}"), "'{q}''中文x'");
        assert_eq!(fmt("{z!r}"), "'\\u200b\\xa0é'");
        assert_eq!(fmt("{a.x}"), "AttributeError: 'str' object has no attribute 'x'");
        assert_eq!(fmt("{a:{b:{c}}}"), "ValueError: Max string recursion exceeded");
        assert_eq!(fmt("{0}"), "ValueError: Format string contains positional fields");
        assert_eq!(fmt("{a!}"), "ValueError: unmatched '{' in format spec");
    }

    /// 逐条核对渲染结果：HB_PYFORMAT_CASES 指向 JSON 行文件（[模板, 结果]）时运行。
    #[test]
    fn fuzz_cases() {
        let Ok(path) = std::env::var("HB_PYFORMAT_CASES") else { return };
        let text = std::fs::read_to_string(path).unwrap();
        let mut bad = 0;
        for line in text.lines() {
            let pair: (String, String) = serde_json::from_str(line).unwrap();
            let got = fmt(&pair.0);
            if got != "<unsupported>" && got != pair.1 {
                bad += 1;
                if bad < 30 {
                    eprintln!("{:?}: py={:?} rs={:?}", pair.0, pair.1, got);
                }
            }
        }
        assert_eq!(bad, 0);
    }
}
