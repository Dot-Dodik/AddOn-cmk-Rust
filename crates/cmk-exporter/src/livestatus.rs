#[cfg(unix)]
use std::io::{Read, Write};
use std::path::Path;
#[cfg(unix)]
use std::time::Duration;

#[allow(dead_code)]
const MAX_LIVESTATUS_RESPONSE_BYTES: usize = 64 * 1024 * 1024; // 64 MiB safety cap

/// Sanitize a value before embedding into a Livestatus Query Language (LQL) filter line.
pub fn clean_lql_val(val: &str) -> String {
    val.replace(['\r', '\n'], " ").trim().to_string()
}

/// Strictly validate a Checkmk host name before using it in LQL queries or external commands.
pub fn is_safe_cmk_hostname(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 128
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Send one or more newline-separated Livestatus external `COMMAND [...]` lines.
/// Livestatus does not return a `fixed16` header for external commands.
#[cfg(unix)]
pub fn send_livestatus_command(
    socket_path: &Path,
    command_lines: &str,
    timeout_sec: u64,
) -> Result<(), String> {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    if !socket_path.exists() {
        return Err(format!(
            "Livestatus socket tidak ditemukan di {}",
            socket_path.display()
        ));
    }

    let payload = format!("{}\n\n", command_lines.trim());
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("Gagal terhubung ke Livestatus socket: {e}"))?;
    let timeout = Some(Duration::from_secs(timeout_sec.max(3)));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    stream
        .write_all(payload.as_bytes())
        .map_err(|e| format!("Gagal mengirim perintah Livestatus: {e}"))?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

#[cfg(not(unix))]
pub fn send_livestatus_command(
    socket_path: &Path,
    _command_lines: &str,
    _timeout_sec: u64,
) -> Result<(), String> {
    Err(format!(
        "Livestatus Unix Socket ({}) hanya tersedia saat dijalankan di server Linux/OMD Checkmk.",
        socket_path.display()
    ))
}

/// Validate a Livestatus `fixed16` 16-byte response header and enforce the 64 MiB allocation cap.
#[allow(dead_code)]
pub fn parse_fixed16_header(header: &[u8; 16]) -> Result<(u16, usize), String> {
    let header_str = std::str::from_utf8(header)
        .map_err(|_| "Header Livestatus bukan ASCII valid".to_string())?;
    let status_code: u16 = header_str[0..3]
        .trim()
        .parse()
        .map_err(|_| format!("Kode status Livestatus tidak valid: {header_str}"))?;
    let content_len: usize = header_str[4..15]
        .trim()
        .parse()
        .map_err(|_| format!("Panjang respons Livestatus tidak valid: {header_str}"))?;
    if content_len > MAX_LIVESTATUS_RESPONSE_BYTES {
        return Err(format!(
            "Ukuran respons Livestatus melebihi batas aman 64 MiB ({content_len} byte)"
        ));
    }
    Ok((status_code, content_len))
}

/// Execute a raw LQL query against Checkmk's local Livestatus Unix socket (`fixed16` framing)
/// and return the raw JSON payload string.
#[cfg(unix)]
pub fn query_livestatus_raw(
    socket_path: &Path,
    lql: &str,
    timeout_sec: u64,
) -> Result<String, String> {
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    if !socket_path.exists() {
        return Err(format!(
            "Livestatus socket tidak ditemukan di {}",
            socket_path.display()
        ));
    }

    let full_query = format!(
        "{}\nOutputFormat: json\nResponseHeader: fixed16\n\n",
        lql.trim()
    );
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("Gagal terhubung ke Livestatus socket: {e}"))?;
    let timeout = Some(Duration::from_secs(timeout_sec.max(3)));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    stream
        .write_all(full_query.as_bytes())
        .map_err(|e| format!("Gagal mengirim query LQL: {e}"))?;
    let _ = stream.shutdown(Shutdown::Write);

    let mut header = [0u8; 16];
    stream
        .read_exact(&mut header)
        .map_err(|e| format!("Gagal membaca header fixed16 Livestatus: {e}"))?;

    let (status_code, content_len) = parse_fixed16_header(&header)?;

    let mut body = vec![0u8; content_len];
    stream
        .read_exact(&mut body)
        .map_err(|e| format!("Respons Livestatus terputus sebelum selesai: {e}"))?;

    let text = String::from_utf8_lossy(&body).into_owned();
    if status_code != 200 {
        let preview: String = text.chars().take(240).collect();
        return Err(format!("Livestatus error {status_code}: {preview}"));
    }
    Ok(if text.trim().is_empty() {
        "[]".to_string()
    } else {
        text
    })
}

#[cfg(not(unix))]
pub fn query_livestatus_raw(
    socket_path: &Path,
    _lql: &str,
    _timeout_sec: u64,
) -> Result<String, String> {
    Err(format!(
        "Livestatus Unix Socket ({}) hanya tersedia saat dijalankan di server Linux/OMD Checkmk.",
        socket_path.display()
    ))
}

/// Minimal, zero-dependency JSON 2D array parser (`Vec<Vec<String>>`) tailored for Livestatus `OutputFormat: json`.
pub fn parse_json_2d_table(raw_json: &str) -> Vec<Vec<String>> {
    let bytes = raw_json.as_bytes();
    let mut i = 0usize;
    skip_ws(bytes, &mut i);
    if i >= bytes.len() || bytes[i] != b'[' {
        return Vec::new();
    }
    i += 1;

    let mut rows = Vec::new();
    loop {
        skip_ws(bytes, &mut i);
        if i >= bytes.len() || bytes[i] == b']' {
            break;
        }
        if bytes[i] == b'[' {
            i += 1;
            let mut row = Vec::new();
            loop {
                skip_ws(bytes, &mut i);
                if i >= bytes.len() || bytes[i] == b']' {
                    if i < bytes.len() {
                        i += 1;
                    }
                    break;
                }
                row.push(parse_scalar_as_string(bytes, &mut i));
                skip_ws(bytes, &mut i);
                if i < bytes.len() && bytes[i] == b',' {
                    i += 1;
                }
            }
            rows.push(row);
        } else {
            let _ = parse_scalar_as_string(bytes, &mut i);
        }
        skip_ws(bytes, &mut i);
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
    }
    rows
}

fn skip_ws(b: &[u8], i: &mut usize) {
    while *i < b.len() && matches!(b[*i], b' ' | b'\t' | b'\r' | b'\n') {
        *i += 1;
    }
}

fn parse_scalar_as_string(b: &[u8], i: &mut usize) -> String {
    skip_ws(b, i);
    if *i >= b.len() {
        return String::new();
    }
    match b[*i] {
        b'"' => parse_json_string(b, i),
        b'[' | b'{' => {
            let open = b[*i];
            let close = if open == b'[' { b']' } else { b'}' };
            let start = *i;
            let mut depth = 0usize;
            let mut in_str = false;
            while *i < b.len() {
                let c = b[*i];
                if in_str {
                    if c == b'\\' {
                        *i += 2;
                        continue;
                    }
                    if c == b'"' {
                        in_str = false;
                    }
                } else if c == b'"' {
                    in_str = true;
                } else if c == open {
                    depth += 1;
                } else if c == close {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        *i += 1;
                        break;
                    }
                }
                *i += 1;
            }
            String::from_utf8_lossy(&b[start..*i]).into_owned()
        }
        _ => {
            let start = *i;
            while *i < b.len()
                && !matches!(b[*i], b',' | b']' | b'}' | b' ' | b'\r' | b'\n' | b'\t')
            {
                *i += 1;
            }
            let tok = String::from_utf8_lossy(&b[start..*i]).into_owned();
            if tok == "null" {
                String::new()
            } else {
                tok
            }
        }
    }
}

fn parse_json_string(b: &[u8], i: &mut usize) -> String {
    *i += 1; // skip opening '"'
    let mut out = String::new();
    while *i < b.len() {
        let c = b[*i];
        *i += 1;
        if c == b'"' {
            break;
        }
        if c == b'\\' && *i < b.len() {
            let esc = b[*i];
            *i += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' if *i + 4 <= b.len() => {
                    if let Ok(hex) = std::str::from_utf8(&b[*i..*i + 4]) {
                        if let Ok(code) = u32::from_str_radix(hex, 16) {
                            if let Some(ch) = char::from_u32(code) {
                                out.push(ch);
                            }
                        }
                    }
                    *i += 4;
                }
                other => out.push(other as char),
            }
        } else {
            // Handle UTF-8 multi-byte sequence intact
            *i -= 1;
            let rest = &b[*i..];
            let s = String::from_utf8_lossy(rest);
            if let Some(ch) = s.chars().next() {
                out.push(ch);
                *i += ch.len_utf8();
            } else {
                *i += 1;
            }
        }
    }
    out
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_livestatus_2d_json_correctly() {
        let raw =
            r#"[["host-a","10.0.0.1",0,"OK - rta 1.2ms\nline2"],["host-b","10.0.0.2",2,null]]"#;
        let rows = parse_json_2d_table(raw);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], "host-a");
        assert_eq!(rows[0][2], "0");
        assert_eq!(rows[0][3], "OK - rta 1.2ms\nline2");
        assert_eq!(rows[1][3], "");
    }

    #[test]
    fn rejects_oversized_fixed16_and_escapes_html_chars() {
        assert!(parse_fixed16_header(b"200         128\n").is_ok());
        assert!(parse_fixed16_header(b"200   100000000\n").is_err());
        let esc = json_escape("\"</script><script>alert(1)&");
        assert!(!esc.contains('<'));
        assert!(!esc.contains('>'));
        assert!(!esc.contains('&'));
        assert!(esc.contains("\\u003c/script\\u003e"));
    }

    #[test]
    fn validates_safe_cmk_hostnames() {
        assert!(is_safe_cmk_hostname("BCPKDR-CORDDLV-SATRIYO"));
        assert!(is_safe_cmk_hostname("host_01.local"));
        assert!(!is_safe_cmk_hostname(""));
        assert!(!is_safe_cmk_hostname("host;COMMAND"));
        assert!(!is_safe_cmk_hostname("host\nname"));
        assert!(!is_safe_cmk_hostname("host name"));
        assert!(!is_safe_cmk_hostname("host/path"));
        assert!(!is_safe_cmk_hostname(&"a".repeat(129)));
    }
}
