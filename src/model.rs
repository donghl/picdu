use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{bail, Result};
use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};

/// 媒体文件大类。数据库中以小写字符串存储,查询友好。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Image,
    Video,
    Audio,
    Archive,
    Doc,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Image => "image",
            Kind::Video => "video",
            Kind::Audio => "audio",
            Kind::Archive => "archive",
            Kind::Doc => "doc",
            Kind::Other => "other",
        }
    }

    pub fn is_media(self) -> bool {
        matches!(self, Kind::Image | Kind::Video | Kind::Audio)
    }

    /// 解析用户输入的 --kind 值(英文或中文别名)。
    pub fn parse(s: &str) -> Result<Kind> {
        match s.trim().to_ascii_lowercase().as_str() {
            "image" | "img" | "图" | "图片" => Ok(Kind::Image),
            "video" | "vid" | "视频" => Ok(Kind::Video),
            "audio" | "aud" | "音频" | "音乐" => Ok(Kind::Audio),
            "archive" | "arch" | "压缩包" => Ok(Kind::Archive),
            "doc" | "document" | "文档" => Ok(Kind::Doc),
            "other" | "其他" => Ok(Kind::Other),
            _ => bail!("未知类型 {s:?},可选: media/all/image/video/audio/archive/doc/other"),
        }
    }

    /// 类型筛选 SQL 条件。虚拟类别:media=除 other 外全部,all=不筛选。
    pub fn condition(col: &str, v: &str) -> Result<Option<String>> {
        match v.trim().to_ascii_lowercase().as_str() {
            "media" | "媒体" => Ok(Some(format!("{col} != 'other'"))),
            "all" | "全部" | "*" => Ok(None),
            other => Ok(Some(format!("{col} = '{}'", Self::parse(other)?.as_str()))),
        }
    }
}

/// 从原始文件名字节中提取扩展名(不区分大小写)。
/// ".gitignore"(整名以点开头)、超长扩展名、空扩展名一律视为无扩展名。
pub fn extract_ext(name: &[u8]) -> Option<&[u8]> {
    let dot = name.iter().rposition(|b| *b == b'.')?;
    if dot == 0 {
        return None;
    }
    let e = &name[dot + 1..];
    if e.is_empty() || e.len() > 10 {
        return None;
    }
    Some(e)
}

/// 扩展名 -> 大类。纯字节匹配,零分配,扫描热路径可用。
pub fn classify(ext: Option<&[u8]>) -> Kind {
    let Some(e) = ext else { return Kind::Other };
    if !e.iter().all(|b| b.is_ascii_alphanumeric()) {
        return Kind::Other;
    }
    let mut buf = [0u8; 10];
    for (i, b) in e.iter().enumerate() {
        buf[i] = b.to_ascii_lowercase();
    }
    match &buf[..e.len()] {
        b"jpg" | b"jpeg" | b"png" | b"gif" | b"webp" | b"heic" | b"heif" | b"avif"
        | b"tif" | b"tiff" | b"bmp" | b"svg" | b"ico" | b"qoi" | b"cr2" | b"nef" | b"arw"
        | b"raf" | b"orf" | b"rw2" | b"sr2" | b"dng" | b"raw" => Kind::Image,
        b"mp4" | b"mov" | b"mkv" | b"avi" | b"m4v" | b"webm" | b"flv" | b"wmv" | b"mpg"
        | b"mpeg" | b"mts" | b"m2ts" | b"ts" | b"3gp" | b"3g2" | b"ogv" | b"vob" | b"rm"
        | b"rmvb" => Kind::Video,
        b"mp3" | b"flac" | b"wav" | b"aac" | b"m4a" | b"ogg" | b"oga" | b"opus" | b"aif"
        | b"aiff" | b"ape" | b"wma" | b"mid" | b"midi" | b"mka" => Kind::Audio,
        b"zip" | b"rar" | b"7z" | b"tar" | b"gz" | b"tgz" | b"bz2" | b"xz" | b"zst"
        | b"iso" => Kind::Archive,
        b"pdf" | b"epub" | b"mobi" | b"azw3" | b"djvu" | b"doc" | b"docx" | b"xls"
        | b"xlsx" | b"ppt" | b"pptx" | b"txt" => Kind::Doc,
        _ => Kind::Other,
    }
}

/// 扫描产出一行文件记录,直接映射 files 表。
pub struct FileRow {
    pub id: i64,
    pub root_id: i64,
    pub dir_id: i64,
    pub name: Vec<u8>,
    pub size: i64,
    pub mtime: i64,
    pub dev: i64,
    pub ino: i64,
    pub nlink: i64,
    pub scan_gen: i64,
    pub kind: Kind,
    pub symt: Option<Vec<u8>>,
}

/// 纳秒精度的 unix 时间。目录跳过判断用,避免秒粒度漏检同秒变更。
pub fn epoch_ns(st: SystemTime) -> i64 {
    match st.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos().min(i64::MAX as u128) as i64,
        Err(e) => -(e.duration().as_nanos().min(i64::MAX as u128) as i64),
    }
}

pub fn epoch_secs(st: SystemTime) -> i64 {
    st.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn fmt_bytes(v: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    if v < 1024 {
        return format!("{v} B");
    }
    let mut v = v as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", UNITS[u])
}

pub fn fmt_ts(ts: i64) -> String {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

/// 解析人写的容量:"512"、"10M"、"1.5G"(1024 进制)。
pub fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    let (num, mul) = match s.chars().last() {
        Some(c) if !c.is_ascii_digit() && c != '.' => {
            let mul = match c.to_ascii_lowercase() {
                'b' => 1,
                'k' => 1u64 << 10,
                'm' => 1u64 << 20,
                'g' => 1u64 << 30,
                't' => 1u64 << 40,
                _ => bail!("无法解析容量 {s:?},后缀支持 B/K/M/G/T"),
            };
            (&s[..s.len() - c.len_utf8()], mul)
        }
        _ => (s, 1),
    };
    let n: f64 = num.trim().parse().map_err(|_| anyhow::anyhow!("无法解析容量 {s:?}"))?;
    if n < 0.0 {
        bail!("容量不能为负: {s}");
    }
    Ok((n * mul as f64) as u64)
}

/// 解析日期:"2024-01-31" 或 "2024-01-31T08:30"(本地时区)-> unix 秒。
pub fn parse_time(s: &str) -> Result<i64> {
    let s = s.trim();
    let dt = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M"))
        .or_else(|_| NaiveDate::parse_from_str(s, "%Y-%m-%d").map(|d| d.and_hms_opt(0, 0, 0).unwrap()))
        .map_err(|_| anyhow::anyhow!("无法解析日期 {s:?},格式: 2024-01-31 或 2024-01-31T08:30"))?;
    Local
        .from_local_datetime(&dt)
        .single()
        .map(|d| d.timestamp())
        .ok_or_else(|| anyhow::anyhow!("日期不在有效时区范围内: {s}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_table() {
        assert_eq!(classify(Some(b"jpg")), Kind::Image);
        assert_eq!(classify(Some(b"HEIC")), Kind::Image);
        assert_eq!(classify(Some(b"mp4")), Kind::Video);
        assert_eq!(classify(Some(b"3gp")), Kind::Video);
        assert_eq!(classify(Some(b"m4a")), Kind::Audio);
        assert_eq!(classify(Some(b"zip")), Kind::Archive);
        assert_eq!(classify(Some(b"pdf")), Kind::Doc);
        assert_eq!(classify(Some(b"rs")), Kind::Other);
        assert_eq!(classify(None), Kind::Other);
    }

    #[test]
    fn ext_extraction() {
        assert_eq!(extract_ext(b"a.jpg"), Some(&b"jpg"[..]));
        assert_eq!(extract_ext(b".gitignore"), None);
        assert_eq!(extract_ext(b"noext"), None);
        assert_eq!(extract_ext(b"a.tar.gz"), Some(&b"gz"[..]));
        assert_eq!(extract_ext(b"trailing."), None);
        assert_eq!(extract_ext("图片 一.jpg".as_bytes()), Some(&b"jpg"[..]));
    }

    #[test]
    fn size_and_time_parse() {
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("2m").unwrap(), 2 << 20);
        assert_eq!(parse_size("1.5G").unwrap(), (1.5 * (1u64 << 30) as f64) as u64);
        assert!(parse_size("-1").is_err());
        assert!(parse_time("2024-01-31").is_ok());
        assert!(parse_time("bad").is_err());
    }

    #[test]
    fn fmt() {
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(2 << 20), "2.0 MiB");
    }
}
