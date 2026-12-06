const FORMATS: &[&str] = &["HEIC", "AVIF", "JPEG XL", "JPEG 2000", "Photoshop", "SVG", "RAW", "WebP", "GIF"];

const OURS: &[&str] = &[
    "pictures coded as ",
    "transparency ",
    "the decoder returned ",
    "only rgb ",
    "only 8-bit ",
    "large documents ",
    "the document ",
    "the file is cut off",
    "the file is damaged",
    "a row of the composite ",
    "the composite uses ",
    "can't allocate ",
    "the frames differ ",
    "frame size differs ",
    "a frame differs ",
    "a picture is far larger ",
];

const TAGGED: &[(&str, &str, &str)] = &[
    ("", "unsupported pixel layout", "This picture's pixel layout isn't supported"),
    ("", "image too large", "The picture is too big to open"),
    ("WebP", "invalid dimensions", "The picture is too big for WebP. Try a smaller size"),
    ("WebP", "partition 0 overflow", "The picture is too detailed for a lossy WebP. Try lossless, or a smaller size"),
];

#[derive(Clone, Copy)]
enum Where {
    Has,
    Starts,
    Ends,
}

use Where::*;

const KNOWN: &[(Where, &[&str], &str)] = &[
    (Has, &["it is damaged, too large, or not supported"], "Snipping couldn't read this file. It may be damaged, too big, or in a format Snipping doesn't support"),
    (Ends, &["is not a picture format snipping reads"], "This isn't a picture format Snipping can open"),
    (Starts, &["no free file name"], "Snipping couldn't find a free name for the result in that folder"),
    (Has, &["the image is empty"], "The picture is empty"),
    (Has, &["the animation is too large"], "This animation is too big to convert. It has too many frames, or they are too large"),
    (Has, &["the file is too large to open"], "The file is too big to open"),
    (Has, &["too large to open", "size exceeds limit"], "The picture is too big to open"),
    (Has, &["colour profile is too large"], "The picture's colour profile is too big"),
    (Has, &["colour profile:"], "The picture's colour profile is damaged or not supported"),
    (Has, &["webp can't be larger"], "A WebP can't be larger than 16384 px on a side (16383 when lossy). Try a smaller size"),
    (Has, &["gif can't be larger"], "A GIF can't be larger than 65535 px on a side. Try a smaller size"),
    (Has, &["the result would be larger than"], "The result would be too big (over 2 GB). Try a smaller size or fewer frames"),
    (Has, &["is too large"], "The converted picture would be too big. Try a smaller size"),
    (Has, &["can't hold more than 8 bits"], "This format can't hold more than 8 bits per colour"),
    (Has, &["only gif and webp can hold an animation"], "Only GIF and WebP can hold an animation"),
    (Has, &["the animation has no frames"], "The animation has no frames"),
    (Has, &["can't start the decoder", "can't find snipping.exe", "no decoder output", "unexpected decoder answer"], "Snipping couldn't get an answer from its file reader. Try again"),
    (Ends, &["decoding failed (internal error)"], "Snipping couldn't decode this file. It may be damaged"),
    (Ends, &["(internal error)"], "Something went wrong inside Snipping while converting this file"),
    (Has, &["started twice", "rgba image"], "Something went wrong inside Snipping while converting this file"),
    (Has, &["frames don't match"], "The animation is damaged: its frames don't match its size"),
    (Has, &["failed to create whole tree"], "Snipping can't create the folder for the results. Check that its drive or network location is connected"),
];

const LONGEST: usize = 160;

pub fn plain(raw: &str) -> String {
    let raw = raw.trim();
    let (reading, inner) = if raw.get(..11).is_some_and(|p| p.eq_ignore_ascii_case("can't read ") || p.eq_ignore_ascii_case("can't open ")) {
        (true, raw.find(": ").map_or("", |at| raw[at + 2..].trim()))
    } else {
        (false, raw)
    };
    if let Some((format, body)) = inner.split_once(": ").filter(|(f, _)| FORMATS.contains(f)) {
        let low = body.to_lowercase();
        if let Some((_, _, text)) = TAGGED.iter().find(|(f, phrase, _)| (f.is_empty() || f == &format) && low.contains(phrase)) {
            return text.to_string();
        }
        if let Some(msg) = os_message(body, false, true) {
            return msg;
        }
        let numbered = low.strip_prefix("frame ").is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()));
        if numbered || OURS.iter().any(|o| low.starts_with(o)) {
            return capped(tidy(&format!("{format}: {}", strip_paths(body))));
        }
        return format!("The {format} step failed. The picture may be damaged, too big, or not supported");
    }
    let low = inner.to_lowercase();
    if let Some((_, _, text)) = KNOWN.iter().find(|(at, phrases, _)| {
        phrases.iter().any(|p| match at {
            Has => low.contains(p),
            Starts => low.starts_with(p),
            Ends => low.ends_with(p),
        })
    }) {
        return text.to_string();
    }
    if let Some(msg) = os_message(inner, reading, false) {
        return msg;
    }
    if low.contains("resize:") {
        return "Snipping couldn't resize the picture".to_string();
    }
    if reading {
        return if low.contains("support") {
            "This picture uses something Snipping can't read yet".to_string()
        } else {
            "Snipping couldn't read the file. It may be damaged, or in a form Snipping can't read yet".to_string()
        };
    }
    let text = tidy(&strip_paths(&strip_os_error(inner)));
    if text.is_empty() { "The conversion failed".to_string() } else { capped(text) }
}

fn os_message(raw: &str, reading: bool, tagged: bool) -> Option<String> {
    let at = raw.find("(os error ")? + "(os error ".len();
    let code: u32 = raw[at..].chars().take_while(char::is_ascii_digit).collect::<String>().parse().ok()?;
    let win = match (code, reading) {
        (2 | 3, true) => Some("The file wasn't found. It may have been moved or deleted"),
        (2 | 3, false) => Some("A file or folder wasn't found. It may have been moved or deleted"),
        (5, true) => Some("Windows denied access to the file"),
        (5, false) => Some("Windows denied access to a file or folder"),
        (32 | 33, true) => Some("Another program is using the file"),
        (32 | 33, false) => Some("Another program is using a file this needs"),
        (39 | 112, _) => Some("The disk is full"),
        (19, _) => Some("The disk is write-protected"),
        (21, _) => Some("The drive isn't ready"),
        (53 | 64 | 67, _) => Some("The network location can't be reached"),
        (123 | 161 | 206, true) => Some("The file's name or path isn't allowed"),
        (123 | 161 | 206, false) => Some("A file name or folder path is too long or not allowed"),
        _ => None,
    };
    if let Some(text) = win {
        return Some(text.to_string());
    }
    if tagged {
        let said = tidy(&strip_paths(&strip_os_error(raw)));
        return Some(if said.is_empty() { "A file couldn't be read or written".to_string() } else { capped(said) });
    }
    reading.then(|| {
        let said = tidy(&strip_os_error(raw));
        if said.is_empty() { "Windows couldn't read the file".to_string() } else { format!("Windows couldn't read the file: {said}") }
    })
}

fn strip_os_error(raw: &str) -> String {
    let Some(at) = raw.find("(os error ") else {
        return raw.to_string();
    };
    let before = raw[..at].trim_end();
    match raw[at..].find(')') {
        Some(end) => format!("{before}{}", &raw[at + end + 1..]),
        None => before.to_string(),
    }
}

fn strip_paths(s: &str) -> String {
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        let drive = i + 2 < c.len() && c[i].is_ascii_alphabetic() && c[i + 1] == ':' && matches!(c[i + 2], '\\' | '/') && (i == 0 || !c[i - 1].is_alphanumeric());
        let unc = i + 1 < c.len() && c[i] == '\\' && c[i + 1] == '\\';
        if drive || unc {
            out.push_str("the file");
            i += 2;
            while i < c.len() && !(c[i] == ':' && c.get(i + 1) == Some(&' ')) {
                i += 1;
            }
        } else {
            out.push(c[i]);
            i += 1;
        }
    }
    out
}

fn tidy(s: &str) -> String {
    let line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = line.trim_end_matches(['.', '。']);
    let mut chars = line.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn capped(s: String) -> String {
    if s.chars().count() <= LONGEST { s } else { s.chars().take(LONGEST - 1).chain(std::iter::once('…')).collect() }
}
