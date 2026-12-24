//! An edit page's form as a browser submits it.

#![allow(dead_code)]

/// The controls of `html` as shown: CRLF line breaks, no unticked box, a
/// colour in lower case, the selected option.
pub fn browser_form(html: &str) -> Form {
    let unescape = |s: &str| {
        s.replace("&quot;", "\"")
            .replace("&#x27;", "'")
            .replace("&#39;", "'")
            .replace("&#x2F;", "/")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&")
    };
    let attr = |tag: &str, name: &str| {
        let open = format!(" {name}=\"");
        let v = &tag[tag.find(&open)? + open.len()..];
        Some(unescape(&v[..v.find('"')?]))
    };
    let mut out = Vec::new();
    for (at, _) in html.match_indices('<') {
        let rest = &html[at..];
        let Some(end) = rest.find('>') else { continue };
        let tag = &rest[..end];
        let Some(name) = attr(tag, "name") else {
            continue;
        };
        let value = if tag.starts_with("<textarea") {
            let body = &rest[end + 1..rest.find("</textarea>").expect("closed")];
            unescape(body.strip_prefix('\n').unwrap_or(body))
        } else if tag.starts_with("<select") {
            let body = &rest[end + 1..rest.find("</select>").expect("closed")];
            let options: Vec<&str> = body.split("<option").skip(1).collect();
            let picked = options.iter().find(|o| o.contains(" selected"));
            let Some(option) = picked.or(options.first()) else {
                continue;
            };
            attr(option, "value").unwrap_or_default()
        } else if tag.starts_with("<input") {
            let ticks = tag.contains(r#"type="checkbox""#);
            if ticks && !tag.contains(" checked") {
                continue;
            }
            let unset = if ticks { "on" } else { "" };
            let shown = attr(tag, "value").unwrap_or_else(|| unset.into());
            if tag.contains(r#"type="color""#) {
                shown.to_lowercase()
            } else {
                shown
            }
        } else {
            continue;
        };
        // The parser reads CRLF as LF; a submit sends CRLF.
        let value = value.replace("\r\n", "\n").replace('\n', "\r\n");
        out.push((name, value));
    }
    Form(out)
}

#[derive(Clone, Debug)]
pub struct Form(pub Vec<(String, String)>);

impl Form {
    pub fn set(mut self, name: &str, value: &str) -> Self {
        self.0.retain(|(k, _)| k != name);
        self.0.push((name.into(), value.into()));
        self
    }

    /// Without the controls whose name holds `part`.
    pub fn without(mut self, part: &str) -> Self {
        self.0.retain(|(k, _)| !k.contains(part));
        self
    }

    /// Without the control `name`: an unticked box.
    pub fn untick(mut self, name: &str) -> Self {
        self.0.retain(|(k, _)| k != name);
        self
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(k, _)| k == name)
    }

    pub fn body(&self) -> String {
        use rustango::http::url_codec::url_encode;
        let pairs = self.0.iter();
        let pairs = pairs.map(|(k, v)| format!("{}={}", url_encode(k), url_encode(v)));
        pairs.collect::<Vec<_>>().join("&")
    }
}
