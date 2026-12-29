//! What a page or a part of one shows, as one word in a name: `domain~id.example.org`,
//! `name~id.example.org~69642f627269616e`. The last part is hex, so any text fits in a page's
//! name, and one question always has one name the kernel can cache.

use std::fmt;

/// A page or a part of one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    /// Which one.
    pub kind: String,
    /// The domain it is about, if it is about one.
    pub host: String,
    /// What it is asked: a name, a filter, a change's number, a proposed change.
    pub arg: String,
}

impl View {
    /// The view `kind`.
    pub fn new(kind: &str) -> View {
        View {
            kind: kind.into(),
            host: String::new(),
            arg: String::new(),
        }
    }
    /// About `host`.
    pub fn host(mut self, host: &str) -> View {
        self.host = host.into();
        self
    }
    /// Asked `arg`.
    pub fn arg(mut self, arg: &str) -> View {
        self.arg = arg.into();
        self
    }
    /// The same question of another view.
    pub fn part(&self, kind: &str) -> View {
        View {
            kind: kind.into(),
            ..self.clone()
        }
    }

    /// The view `text` names.
    pub fn parse(text: &str) -> Option<View> {
        let mut parts = text.split('~');
        let kind = parts.next()?;
        let host = parts.next().unwrap_or_default();
        let hex = parts.next().unwrap_or_default();
        if parts.next().is_some()
            || kind.is_empty()
            || !hex.len().is_multiple_of(2)
            || !hex.is_ascii()
        {
            return None;
        }
        let bytes = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).ok())
            .collect::<Option<Vec<u8>>>()?;
        Some(
            View::new(kind)
                .host(host)
                .arg(&String::from_utf8(bytes).ok()?),
        )
    }
}

impl fmt::Display for View {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.kind)?;
        if !self.host.is_empty() || !self.arg.is_empty() {
            write!(f, "~{}", self.host)?;
        }
        if !self.arg.is_empty() {
            f.write_str("~")?;
            for byte in self.arg.bytes() {
                write!(f, "{byte:02x}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_reads_back_as_it_was_written() {
        for view in [
            View::new("domains"),
            View::new("domains").arg("id.example.org"),
            View::new("domain").host("id.example.org"),
            View::new("name").host("id.example.org").arg("id/brian"),
            View::new("trial")
                .host("id.example.org")
                .arg("target=é ~ %2F"),
        ] {
            assert_eq!(View::parse(&view.to_string()), Some(view));
        }
        for bad in [
            "",
            "~x",
            "name~h~6",
            "name~h~zz",
            "name~h~ff",
            "name~h~61~61",
            "n~h~é1",
        ] {
            assert_eq!(View::parse(bad), None, "{bad}");
        }
    }
}
