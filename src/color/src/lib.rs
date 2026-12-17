//! CSS- and mpv-form color string parsing. Both parsers pack the result
//! into a 24-bit RGB integer and fail with [`MalformedColor`] on anything else.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb(u32);

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("malformed color {0:?}")]
pub struct MalformedColor(String);

impl MalformedColor {
    fn from_bytes(text: &[u8]) -> Self {
        Self(String::from_utf8_lossy(text).into_owned())
    }
}

impl Rgb {
    #[must_use]
    pub const fn from_packed(rgb: u32) -> Self {
        Self(rgb & 0x00FF_FFFF)
    }

    #[must_use]
    pub const fn packed(self) -> u32 {
        self.0
    }

    /// # Errors
    /// [`MalformedColor`] when `value` is neither `#RGB` nor `#RRGGBB`.
    pub fn from_css(value: &str) -> Result<Self, MalformedColor> {
        parse_cef(value.as_bytes())
    }
}

impl fmt::Display for Rgb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{:06x}", self.0)
    }
}

const fn parse_hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(10 + c - b'a'),
        b'A'..=b'F' => Some(10 + c - b'A'),
        _ => None,
    }
}

fn parse_hex_byte(s: &[u8]) -> Option<u8> {
    if s.len() != 2 {
        return None;
    }
    let hi = parse_hex_nibble(s[0])?;
    let lo = parse_hex_nibble(s[1])?;
    Some((hi << 4) | lo)
}

fn pack(r: u8, g: u8, b: u8) -> Rgb {
    Rgb((u32::from(r) << 16) | (u32::from(g) << 8) | u32::from(b))
}

fn parse_rrggbb(hex: &[u8]) -> Option<Rgb> {
    if hex.len() != 6 {
        return None;
    }
    Some(pack(
        parse_hex_byte(&hex[0..2])?,
        parse_hex_byte(&hex[2..4])?,
        parse_hex_byte(&hex[4..6])?,
    ))
}

fn parse_rgb_shorthand(hex: &[u8]) -> Option<Rgb> {
    let &[r, g, b] = hex else {
        return None;
    };
    Some(pack(
        parse_hex_nibble(r)? * 0x11,
        parse_hex_nibble(g)? * 0x11,
        parse_hex_nibble(b)? * 0x11,
    ))
}

/// Parse a `<meta name="theme-color">` value: `#RGB` or `#RRGGBB`.
///
/// # Errors
/// [`MalformedColor`] on any other input.
pub fn parse_cef(s: &[u8]) -> Result<Rgb, MalformedColor> {
    s.strip_prefix(b"#")
        .and_then(|hex| parse_rgb_shorthand(hex).or_else(|| parse_rrggbb(hex)))
        .ok_or_else(|| MalformedColor::from_bytes(s))
}

fn parse_unit_float(s: &[u8]) -> Option<f64> {
    if s.is_empty() {
        return None;
    }
    let txt = std::str::from_utf8(s).ok()?;
    let v: f64 = txt.parse().ok()?;
    if !v.is_finite() || !(0.0..=1.0).contains(&v) {
        return None;
    }
    Some(v)
}

fn scale(v: f64) -> u8 {
    (v * 255.0).round() as u8
}

fn parse_unit_components(s: &[u8]) -> Option<Rgb> {
    let components = s
        .split(|&c| c == b'/')
        .map(parse_unit_float)
        .collect::<Option<Vec<f64>>>()?;
    match components[..] {
        [gray, _] => Some(pack(scale(gray), scale(gray), scale(gray))),
        [r, g, b] | [r, g, b, _] => Some(pack(scale(r), scale(g), scale(b))),
        _ => None,
    }
}

/// Parse any form mpv emits or accepts (`third_party/mpv/options/m_option.c`
/// :2079-2147). mpv's `print_color` emits `#AARRGGBB` — alpha first. Does NOT
/// accept CSS `#RGB`.
///
/// # Errors
/// [`MalformedColor`] on any other input.
pub fn parse_mpv(s: &[u8]) -> Result<Rgb, MalformedColor> {
    match s.strip_prefix(b"#") {
        Some([_, _, rgb @ ..]) if rgb.len() == 6 => parse_rrggbb(rgb),
        Some(hex) => parse_rrggbb(hex),
        None => parse_unit_components(s),
    }
    .ok_or_else(|| MalformedColor::from_bytes(s))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cef(s: &str) -> Result<u32, MalformedColor> {
        parse_cef(s.as_bytes()).map(Rgb::packed)
    }
    fn mpv(s: &str) -> Result<u32, MalformedColor> {
        parse_mpv(s.as_bytes()).map(Rgb::packed)
    }

    #[test]
    fn rgb_displays_as_hex() {
        assert_eq!(Rgb::from_packed(0x0010_1010).to_string(), "#101010");
        assert_eq!(Rgb::from_packed(0x00ab_cdef).to_string(), "#abcdef");
        assert_eq!(Rgb::from_packed(0x0000_0000).to_string(), "#000000");
    }

    #[test]
    fn cef_empty_or_non_hash_is_malformed() {
        assert_eq!(cef(""), Err(MalformedColor(String::new())));
        assert_eq!(cef("garbage"), Err(MalformedColor("garbage".to_owned())));
        assert_eq!(cef("blue"), Err(MalformedColor("blue".to_owned())));
        assert_eq!(
            cef("rgb(0,0,255)"),
            Err(MalformedColor("rgb(0,0,255)".to_owned()))
        );
        assert_eq!(cef("000000"), Err(MalformedColor("000000".to_owned())));
        assert_eq!(cef("#"), Err(MalformedColor("#".to_owned())));
    }

    #[test]
    fn cef_rrggbb() {
        assert_eq!(cef("#000000"), Ok(0x0000_0000));
        assert_eq!(cef("#FFFFFF"), Ok(0x00FF_FFFF));
        assert_eq!(cef("#FF00FF"), Ok(0x00FF_00FF));
        assert_eq!(cef("#0000FF"), Ok(0x0000_00FF));
        assert_eq!(cef("#abcdef"), Ok(0x00AB_CDEF));
        assert_eq!(cef("#202020"), Ok(0x0020_2020));
        assert_eq!(cef("#101010"), Ok(0x0010_1010));
    }

    #[test]
    fn cef_rgb_shorthand() {
        assert_eq!(cef("#000"), Ok(0x0000_0000));
        assert_eq!(cef("#fff"), Ok(0x00FF_FFFF));
        assert_eq!(cef("#abc"), Ok(0x00AA_BBCC));
        assert_eq!(cef("#f0f"), Ok(0x00FF_00FF));
    }

    #[test]
    fn cef_rejects_mpv_and_weird_lengths() {
        assert_eq!(
            cef("#FF0000FF"),
            Err(MalformedColor("#FF0000FF".to_owned()))
        );
        assert_eq!(cef("#0/0/1"), Err(MalformedColor("#0/0/1".to_owned())));
        assert_eq!(cef("0/0/1"), Err(MalformedColor("0/0/1".to_owned())));
        assert_eq!(cef("#ab"), Err(MalformedColor("#ab".to_owned())));
        assert_eq!(cef("#abcd"), Err(MalformedColor("#abcd".to_owned())));
        assert_eq!(cef("#abcde"), Err(MalformedColor("#abcde".to_owned())));
        assert_eq!(cef("#abcdefg"), Err(MalformedColor("#abcdefg".to_owned())));
    }

    #[test]
    fn cef_malformed_hex() {
        assert_eq!(cef("#zzz"), Err(MalformedColor("#zzz".to_owned())));
        assert_eq!(cef("#zzzzzz"), Err(MalformedColor("#zzzzzz".to_owned())));
        assert_eq!(cef("#ab cdef"), Err(MalformedColor("#ab cdef".to_owned())));
        assert_eq!(cef("# 00000"), Err(MalformedColor("# 00000".to_owned())));
    }

    #[test]
    fn mpv_empty() {
        assert_eq!(mpv(""), Err(MalformedColor(String::new())));
    }

    #[test]
    fn mpv_hash_rrggbb() {
        assert_eq!(mpv("#000000"), Ok(0));
        assert_eq!(mpv("#FFFFFF"), Ok(0x00FF_FFFF));
        assert_eq!(mpv("#abcdef"), Ok(0x00AB_CDEF));
    }

    #[test]
    fn mpv_hash_aarrggbb_drops_alpha() {
        assert_eq!(mpv("#00FFFFFF"), Ok(0x00FF_FFFF));
        assert_eq!(mpv("#FFAA0000"), Ok(0x00AA_0000));
        assert_eq!(mpv("#80FF00FF"), Ok(0x00FF_00FF));
    }

    #[test]
    fn mpv_hash_rejects_other_lengths() {
        assert_eq!(mpv("#"), Err(MalformedColor("#".to_owned())));
        assert_eq!(mpv("#abc"), Err(MalformedColor("#abc".to_owned())));
        assert_eq!(mpv("#abcde"), Err(MalformedColor("#abcde".to_owned())));
        assert_eq!(mpv("#abcdefg"), Err(MalformedColor("#abcdefg".to_owned())));
    }

    #[test]
    fn mpv_slash_form() {
        // 3 components: r/g/b
        assert_eq!(mpv("1/0/0"), Ok(0x00FF_0000));
        assert_eq!(mpv("0/1/0"), Ok(0x0000_FF00));
        assert_eq!(mpv("0/0/1"), Ok(0x0000_00FF));
        assert_eq!(mpv("0.5/0.5/0.5"), Ok(pack(128, 128, 128).packed()));
        // 4 components: r/g/b/a, alpha dropped
        assert_eq!(mpv("1/0/0/0.5"), Ok(0x00FF_0000));
        // 1 = gray
        assert_eq!(mpv("0.5"), Err(MalformedColor("0.5".to_owned()))); // no slash -> error
        assert_eq!(mpv("0.5/"), Err(MalformedColor("0.5/".to_owned()))); // empty tok
    }

    #[test]
    fn mpv_slash_gray_forms() {
        // single value with trailing slash isn't valid (empty 2nd tok)
        // 2 components: gray+alpha (alpha dropped, value used as gray)
        assert_eq!(mpv("1/0"), Ok(0x00FF_FFFF));
        assert_eq!(mpv("0/1"), Ok(0x0000_0000));
    }

    #[test]
    fn mpv_slash_out_of_range() {
        assert_eq!(mpv("1.5/0/0"), Err(MalformedColor("1.5/0/0".to_owned())));
        assert_eq!(mpv("-0.1/0/0"), Err(MalformedColor("-0.1/0/0".to_owned())));
        assert_eq!(mpv("nan/0/0"), Err(MalformedColor("nan/0/0".to_owned())));
    }

    #[test]
    fn mpv_slash_too_many_fields() {
        assert_eq!(
            mpv("1/0/0/0/0"),
            Err(MalformedColor("1/0/0/0/0".to_owned()))
        );
    }

    #[test]
    fn mpv_no_slash_is_error() {
        assert_eq!(mpv("garbage"), Err(MalformedColor("garbage".to_owned())));
        assert_eq!(mpv("123"), Err(MalformedColor("123".to_owned())));
    }
}
