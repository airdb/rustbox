//! Deb822 (RFC822-like) control file parser and Debian Policy version comparator.

use std::cmp::Ordering;

/// A single Deb822 stanza preserving original field ordering.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stanza {
    pub fields: Vec<(String, String)>,
}

impl Stanza {
    /// Case-insensitive field lookup.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    /// Insert or replace a field (case-insensitive match).
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key = key.into();
        let value = value.into();
        if let Some((_, existing)) = self
            .fields
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(&key))
        {
            *existing = value;
        } else {
            self.fields.push((key, value));
        }
    }

    /// Serialize back to canonical Deb822 format.
    pub fn to_deb822(&self) -> String {
        let mut out = String::new();
        for (k, v) in &self.fields {
            if v.contains('\n') {
                let mut lines = v.lines();
                if let Some(first) = lines.next() {
                    out.push_str(k);
                    out.push_str(": ");
                    out.push_str(first);
                    out.push('\n');
                }
                for rest in lines {
                    out.push(' ');
                    out.push_str(rest);
                    out.push('\n');
                }
            } else {
                out.push_str(k);
                out.push_str(": ");
                out.push_str(v);
                out.push('\n');
            }
        }
        out
    }
}

/// Strip PGP clearsign envelope from an `InRelease` file if present.
pub fn strip_pgp_clearsign(input: &str) -> String {
    if !input.contains("-----BEGIN PGP SIGNED MESSAGE-----") {
        return input.to_string();
    }

    let mut out = String::with_capacity(input.len());
    let mut in_body = false;
    let mut saw_header_end = false;

    for line in input.lines() {
        let trimmed = line.trim_end_matches('\r');
        if trimmed == "-----BEGIN PGP SIGNED MESSAGE-----" {
            in_body = true;
            saw_header_end = false;
            continue;
        }
        if trimmed == "-----BEGIN PGP SIGNATURE-----" {
            break;
        }
        if !in_body {
            continue;
        }
        if !saw_header_end {
            if trimmed.is_empty() {
                saw_header_end = true;
            }
            continue;
        }
        // RFC 4880 dash-escaped lines start with "- ".
        let unescaped = trimmed.strip_prefix("- ").unwrap_or(trimmed);
        out.push_str(unescaped);
        out.push('\n');
    }

    out
}

/// Parse one or more blank-line-separated Deb822 stanzas.
pub fn parse_stanzas(input: &str) -> Vec<Stanza> {
    let mut stanzas = Vec::new();
    let mut current = Stanza::default();

    for raw_line in input.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            if !current.fields.is_empty() {
                stanzas.push(std::mem::take(&mut current));
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, last_val)) = current.fields.last_mut() {
                if !last_val.is_empty() {
                    last_val.push('\n');
                }
                last_val.push_str(line.trim_start());
            }
            continue;
        }

        if let Some((key, val)) = line.split_once(':') {
            current
                .fields
                .push((key.trim().to_string(), val.trim().to_string()));
        }
    }

    if !current.fields.is_empty() {
        stanzas.push(current);
    }

    stanzas
}

/// Compare two Debian package versions following Debian Policy §5.6.12:
/// `[epoch:]upstream_version[-debian_revision]`.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (epoch_a, rest_a) = split_epoch(a);
    let (epoch_b, rest_b) = split_epoch(b);
    match epoch_a.cmp(&epoch_b) {
        Ordering::Equal => {}
        ord => return ord,
    }

    let (up_a, rev_a) = split_revision(rest_a);
    let (up_b, rev_b) = split_revision(rest_b);

    match compare_version_part(up_a, up_b) {
        Ordering::Equal => compare_version_part(rev_a, rev_b),
        ord => ord,
    }
}

/// Evaluate a Debian version constraint (`<<`, `<=`, `=`, `>=`, `>>`).
pub fn satisfies_constraint(installed: &str, op: &str, required: &str) -> bool {
    let ord = compare_versions(installed, required);
    match op.trim() {
        "<<" | "<" => ord == Ordering::Less,
        "<=" => ord != Ordering::Greater,
        "=" | "==" => ord == Ordering::Equal,
        ">=" => ord != Ordering::Less,
        ">>" | ">" => ord == Ordering::Greater,
        _ => true,
    }
}

fn split_epoch(v: &str) -> (u64, &str) {
    if let Some((epoch_str, rest)) = v.split_once(':')
        && let Ok(epoch) = epoch_str.parse::<u64>()
    {
        return (epoch, rest);
    }
    (0, v)
}

fn split_revision(v: &str) -> (&str, &str) {
    if let Some((up, rev)) = v.rsplit_once('-') {
        (up, rev)
    } else {
        (v, "")
    }
}

fn char_order(c: Option<u8>) -> i32 {
    match c {
        Some(b'~') => -1,
        None => 0,
        Some(b) if b.is_ascii_alphabetic() => i32::from(b),
        Some(b) => i32::from(b) + 256,
    }
}

fn compare_version_part(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut ia = 0usize;
    let mut ib = 0usize;

    while ia < ab.len() || ib < bb.len() {
        // 1. Compare non-digit prefixes byte-by-byte with Debian's `~` < end < alpha < non-alpha order.
        while (ia < ab.len() && !ab[ia].is_ascii_digit())
            || (ib < bb.len() && !bb[ib].is_ascii_digit())
        {
            let ca = if ia < ab.len() && !ab[ia].is_ascii_digit() {
                Some(ab[ia])
            } else {
                None
            };
            let cb = if ib < bb.len() && !bb[ib].is_ascii_digit() {
                Some(bb[ib])
            } else {
                None
            };
            match char_order(ca).cmp(&char_order(cb)) {
                Ordering::Equal => {}
                ord => return ord,
            }
            if ca.is_some() {
                ia += 1;
            }
            if cb.is_some() {
                ib += 1;
            }
        }

        // 2. Skip leading zeros in numeric runs.
        while ia < ab.len() && ab[ia] == b'0' {
            ia += 1;
        }
        while ib < bb.len() && bb[ib] == b'0' {
            ib += 1;
        }

        // 3. Compare numeric runs by length first, then lexicographically.
        let start_a = ia;
        while ia < ab.len() && ab[ia].is_ascii_digit() {
            ia += 1;
        }
        let start_b = ib;
        while ib < bb.len() && bb[ib].is_ascii_digit() {
            ib += 1;
        }

        let num_a = &ab[start_a..ia];
        let num_b = &bb[start_b..ib];
        match num_a.len().cmp(&num_b.len()).then_with(|| num_a.cmp(num_b)) {
            Ordering::Equal => {}
            ord => return ord,
        }
    }

    Ordering::Equal
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_deb822_with_multiline_fields() {
        let text = "\
Package: curl
Version: 7.88.1-10+deb12u5
Description: command line tool for transferring data
 curl is a command line tool
 supporting HTTP and HTTPS.

Package: zlib1g
Version: 1:1.2.13.dfsg-1
";
        let stanzas = parse_stanzas(text);
        assert_eq!(stanzas.len(), 2);
        assert_eq!(stanzas[0].get("package"), Some("curl"));
        assert!(
            stanzas[0]
                .get("Description")
                .unwrap()
                .contains("supporting HTTP")
        );
        assert_eq!(stanzas[1].get("Version"), Some("1:1.2.13.dfsg-1"));
    }

    #[test]
    fn compares_debian_versions_accurately() {
        assert_eq!(compare_versions("1.0~beta1", "1.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0~beta1", "1.0~beta2"), Ordering::Less);
        assert_eq!(compare_versions("1:1.0", "2.0"), Ordering::Greater);
        assert_eq!(compare_versions("1.2.10", "1.2.2"), Ordering::Greater);
        assert_eq!(compare_versions("1.0-1", "1.0-2"), Ordering::Less);
        assert_eq!(compare_versions("1.0-0", "1.0"), Ordering::Equal);
        assert!(satisfies_constraint("2.36-9+deb12u4", ">=", "2.34"));
        assert!(satisfies_constraint("1.0~rc1", "<<", "1.0"));
    }

    #[test]
    fn strips_inrelease_pgp_clearsign() {
        let signed = "\
-----BEGIN PGP SIGNED MESSAGE-----
Hash: SHA256

Origin: Debian
Suite: stable
-----BEGIN PGP SIGNATURE-----

iQIzBAEBCAAdFiEE...
-----END PGP SIGNATURE-----
";
        let stripped = strip_pgp_clearsign(signed);
        let stanzas = parse_stanzas(&stripped);
        assert_eq!(stanzas.len(), 1);
        assert_eq!(stanzas[0].get("Origin"), Some("Debian"));
        assert_eq!(stanzas[0].get("Suite"), Some("stable"));
    }
}
