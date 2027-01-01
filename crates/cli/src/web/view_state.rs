//! The state of a page as a reader needs it: controls and text side by side
//! in the first answer, every address and name once. Only for the known
//! control schema; anything else is shown as it came.
use super::{compact_select_choices, is_link, quote, repeated_links, v2_presentation_default};
use serde_json::{json, Value};

/// Room for the controls ahead of the text. The rest of them follows it.
const FIRST_CONTROLS: usize = 2600;
/// The runtime hands over at most this much text (UTF-16 units).
const TEXT_LIMIT: usize = 8000;

pub(super) fn known(result: &Value) -> bool {
    result["actionable_schema"] == "greppy.web.actionable.v2" && result["actionables"].is_array()
}

pub(super) fn render(result: &Value) -> String {
    let mut out = String::new();
    if let Some(failed) = result["navigation_failed"].as_str() {
        out.push_str(&format!(
            "the page tried to lead on and did not arrive: {}\nstill shown:\n",
            quote(failed)
        ));
    }
    for key in ["title", "url"] {
        if let Some(value) = result.get(key).filter(|value| !value.is_null()) {
            out.push_str(&format!("{key}: {value}\n"));
        }
    }
    let actions = result["actionables"].as_array().expect("checked");
    let repeated = repeated_links(actions);
    let origin = origin(result["url"].as_str().unwrap_or(""));
    let mut short_addresses = false;
    let rows: Vec<(bool, String)> = actions
        .iter()
        .zip(&repeated)
        .filter(|(_, again)| !**again)
        .map(|(control, _)| {
            let (row, short) = row(control, origin);
            short_addresses |= short;
            (is_link(control), row)
        })
        .collect();

    let text = result["text"].as_str().map(without_empty_lines);
    let text_len = text.as_ref().map_or(0, String::len);
    let first = first_rows(&rows, text_len);
    let shown = first.iter().filter(|first| **first).count();

    out.push_str(&format!("controls: {} returned", actions.len()));
    match actions.len() - rows.len() {
        0 => {}
        left_out => out.push_str(&format!(
            "; {left_out} repeated or unnamed links to an address listed here left out"
        )),
    }
    if shown < rows.len() {
        out.push_str(&format!("; {} more after the text", rows.len() - shown));
    }
    if short_addresses {
        out.push_str(&format!("; addresses without a host are on {origin}"));
    }
    out.push('\n');
    let list = |out: &mut String, wanted: bool| {
        for ((_, row), _) in rows
            .iter()
            .zip(&first)
            .filter(|(_, first)| **first == wanted)
        {
            out.push_str(row);
            out.push('\n');
        }
    };
    list(&mut out, true);
    match &text {
        Some(text) => out.push_str(&format!("text: {}\n", quote(text))),
        None => {
            if let Some(text) = result.get("text").filter(|text| !text.is_null()) {
                out.push_str(&format!("text: {text}\n"));
            }
        }
    }
    if result["text"]
        .as_str()
        .is_some_and(|text| text.encode_utf16().count() >= TEXT_LIMIT)
    {
        out.push_str("the text is cut here; all of it: greppy web read\n");
    }
    if shown < rows.len() {
        out.push_str("more controls:\n");
        list(&mut out, false);
    }
    remaining_fields(&mut out, result, actions, text.as_deref().unwrap_or(""));
    out
}

/// Fields, buttons and states come first, then links in page order, until the
/// room is used up. Without text there is nothing to make room for.
fn first_rows(rows: &[(bool, String)], text_len: usize) -> Vec<bool> {
    let total: usize = rows.iter().map(|(_, row)| row.len() + 1).sum();
    let room = FIRST_CONTROLS.max(super::BUDGET.saturating_sub(text_len + 1200));
    if text_len == 0 || total <= room {
        return vec![true; rows.len()];
    }
    let mut first = vec![false; rows.len()];
    let mut used = 0;
    for links in [false, true] {
        for (index, (is_link, row)) in rows.iter().enumerate() {
            if *is_link == links {
                used += row.len() + 1;
                if used > room {
                    return first;
                }
                first[index] = true;
            }
        }
    }
    first
}

fn row(control: &Value, origin: &str) -> (String, bool) {
    let Some(fields) = control.as_object() else {
        return (format!("unrecognized control record: {control}"), false);
    };
    let word = |value: &Value| match value.as_str() {
        Some(word)
            if !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"@-_".contains(&b)) =>
        {
            word.to_owned()
        }
        _ => value.to_string(),
    };
    let role = control.get("role").filter(|role| !role.is_null());
    let tag = &control["tag"];
    let kind = word(role.unwrap_or(tag));
    let mut row = format!("{} {kind}", word(&control["ref"]));
    // `select` takes other commands than the text field of the same role.
    if role.is_some() && kind == "combobox" && !tag.is_null() {
        row.push_str(&format!(" tag={}", word(tag)));
    }
    let name = squeezed(&control["name"]);
    let text = squeezed(&control["text"]);
    let value = squeezed(&control["value"]);
    if !name.is_empty() {
        row.push_str(&format!(" {}", quote(&name)));
    }
    let repeats = text == name
        || text == value
        || (is_link(control) && text.starts_with(&name) && !name.is_empty());
    if !text.is_empty() && !repeats {
        row.push_str(&format!(" text={}", quote(&text)));
    }
    let kind_of_input = control["type"].as_str().unwrap_or("");
    let ticked = matches!(kind_of_input, "checkbox" | "radio");
    let says_only_ticked = ticked && control["value"] == "on";
    if !control["value"].is_null() && !says_only_ticked {
        row.push_str(&format!(" value={}", control["value"]));
    }
    let said = kind == kind_of_input
        || (kind == "button" && matches!(kind_of_input, "submit" | "button"))
        || (kind == "textbox" && kind_of_input == "text")
        || (kind == "searchbox" && kind_of_input == "search");
    if !control["type"].is_null() && !said {
        row.push_str(&format!(" type={}", word(&control["type"])));
    }
    for key in ["checked", "selected", "disabled", "expanded", "invalid"] {
        if let Some(state) = fields.get(key).filter(|state| !state.is_null()) {
            if !v2_presentation_default(key, state) {
                row.push_str(&format!(" {key}={state}"));
            }
        }
    }
    let mut short = false;
    if let Some(href) = control["href"].as_str() {
        let address = readable(href);
        let address = match address.strip_prefix(origin) {
            Some(path)
                if !origin.is_empty() && path.starts_with('/') && !path.starts_with("//") =>
            {
                short = true;
                path
            }
            _ => &address,
        };
        let plain = !address.is_empty()
            && !address.contains(|ch: char| ch.is_whitespace() || ch.is_control() || ch == '"');
        row.push(' ');
        row.push_str(&if plain {
            address.to_owned()
        } else {
            quote(address)
        });
    } else if !control["href"].is_null() {
        row.push_str(&format!(" href={}", control["href"]));
    }
    for (key, value) in fields {
        let shown = [
            "ref",
            "role",
            "tag",
            "name",
            "text",
            "value",
            "type",
            "checked",
            "selected",
            "disabled",
            "expanded",
            "invalid",
            "href",
            "name_source",
        ]
        .contains(&key.as_str());
        if shown || v2_presentation_default(key, value) {
            continue;
        }
        if key == "select_choices" {
            if let Some(compact) = compact_select_choices(value) {
                row.push_str(&format!(" {key}={compact}"));
                continue;
            }
        }
        let key = if key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            key.clone()
        } else {
            quote(key)
        };
        row.push_str(&format!(" {key}={value}"));
    }
    (row, short)
}

/// What else the runtime said, except what the rows and the text say already.
fn remaining_fields(out: &mut String, result: &Value, actions: &[Value], text: &str) {
    let text = words(text);
    for (key, value) in result.as_object().into_iter().flatten() {
        let said = match key.as_str() {
            "title"
            | "url"
            | "navigation_failed"
            | "text"
            | "actionables"
            | "session_id"
            | "tab_id"
            | "untrusted_content_boundary"
            | "actionable_schema" => true,
            "ref_count" => value.as_u64() == Some(actions.len() as u64),
            "refs_truncated" => value == &Value::Bool(false),
            "headings" => value.as_array().is_some_and(|headings| {
                headings
                    .iter()
                    .all(|heading| heading.as_str().is_some_and(|h| text.contains(&words(h))))
            }),
            _ => false,
        };
        if said || value.is_null() || value == &json!([]) {
            continue;
        }
        if let ("links", Some(links)) = (key.as_str(), value.as_array()) {
            let new = links.iter().filter(|link| {
                // One without words, such as a jump to the top, helps nobody.
                !(squeezed(&link["text"]).is_empty() && link["href"].is_string()
                    || actions
                        .iter()
                        .any(|control| control["href"] == link["href"]))
            });
            let new: Vec<_> = new.collect();
            if !new.is_empty() {
                out.push_str(&format!("{}: {}\n", quote(key), json!(new)));
            }
            continue;
        }
        if key == "working_scope" && super::scope_projection::is_empty_dialog(value) {
            let name = squeezed(&value["name"]);
            let name = Some(name).filter(|name| !name.is_empty());
            let name = name.map_or(String::new(), |name| format!(" {}", quote(&name)));
            out.push_str(&format!("a dialog{name} without text lies over the page\n"));
            continue;
        }
        if key == "working_scope" {
            if let Some(rest) = page_scope(value) {
                if rest != json!({}) {
                    out.push_str(&format!("{}: {rest}\n", quote(key)));
                }
                continue;
            }
        }
        if key == "frames" {
            // Of another site, so not readable here, but its address opens it.
            for frame in value.as_array().into_iter().flatten() {
                let title = squeezed(&frame["title"]);
                let title = Some(title).filter(|title| !title.is_empty());
                let title = title.map_or(String::new(), |title| format!(" {}", quote(&title)));
                out.push_str(&format!(
                    "closed frame{title}, to see it: web open {}\n",
                    frame["src"]
                ));
            }
            continue;
        }
        out.push_str(&format!("{}: {value}\n", quote(key)));
    }
}

/// The working scope of a page without a dialog says little: only what
/// differs from that is left. `None` for a scope of another kind.
fn page_scope(scope: &Value) -> Option<Value> {
    if scope["schema"] != "greppy.web.working-scope.v1" || scope["kind"] != "page" {
        return None;
    }
    let mut rest = scope.as_object()?.clone();
    rest.retain(|key, value| {
        let usual = match key.as_str() {
            "schema" | "kind" | "actionable_refs" => true,
            "focus_source" => scope["focus_ref"].is_null(),
            "native_modal_detection" => value == "supported",
            "background_location" => scope["background_count"] == 0,
            _ => false,
        };
        let nothing =
            value.is_null() || value == &json!(0) || value == &json!(false) || value == &json!([]);
        !(usual || nothing)
    });
    Some(Value::Object(rest))
}

/// `https://host` of an address, without the slash after it.
fn origin(url: &str) -> &str {
    let Some(host) = url.find("://").map(|at| at + 3) else {
        return "";
    };
    if !url.starts_with("http") {
        return "";
    }
    let end = url[host..]
        .find(['/', '?', '#'])
        .map_or(url.len(), |at| host + at);
    &url[..end]
}

/// An address with its letters readable: `Gr%C3%BCndung` as `Gründung`. A
/// browser writes both the same way. Everything else stays encoded.
fn readable(href: &str) -> String {
    let bytes = href.as_bytes();
    let mut out = String::with_capacity(href.len());
    let mut at = 0;
    while at < bytes.len() {
        let mut raw = Vec::new();
        let mut end = at;
        while raw.len() < 4 && bytes.get(end) == Some(&b'%') {
            let Some(byte) = href
                .get(end + 1..end + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            else {
                break;
            };
            raw.push(byte);
            end += 3;
            if byte < 0x80 {
                break;
            }
            if let Ok(letter) = std::str::from_utf8(&raw) {
                if letter.chars().all(char::is_alphabetic) {
                    out.push_str(letter);
                    at = end;
                }
                break;
            }
        }
        if at != end || raw.is_empty() {
            let ch = href[at..].chars().next().expect("a character is left");
            out.push(ch);
            at += ch.len_utf8();
        }
    }
    out
}

pub(super) fn squeezed(value: &Value) -> String {
    let text = words(value.as_str().unwrap_or(""));
    // A name made of icon glyphs says nothing.
    if text
        .chars()
        .all(|ch| ch.is_whitespace() || ('\u{e000}'..='\u{f8ff}').contains(&ch))
    {
        return String::new();
    }
    text
}

fn words(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn without_empty_lines(text: &str) -> String {
    text.lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_get_short_but_stay_the_same_address() {
        for (href, shown) in [
            ("https://a.test/Gr%C3%BCndung", "/Gründung"),
            ("https://a.test/a%20b%2Fc%FC", "/a%20b%2Fc%FC"),
            ("https://a.test//evil.test/x", "https://a.test//evil.test/x"),
            ("https://a.test.evil/x", "https://a.test.evil/x"),
            ("https://a.test/%E2%80%AE%22x", "/%E2%80%AE%22x"),
            ("https://a.test/100%", "/100%"),
            ("javascript:void(0);", "javascript:void(0);"),
        ] {
            let control = json!({"ref":"@1", "role":"link", "tag":"a", "name":"N", "href":href});
            let (row, _) = row(&control, origin("https://a.test/start?x#y"));
            assert_eq!(row, format!("@1 link \"N\" {shown}"));
        }
    }

    #[test]
    fn a_page_that_did_not_arrive_is_named_once_above_the_last_one() {
        let shown = render(
            &json!({"title":"Form", "url":"https://a.test/", "actionables":[],
            "text":"Send", "navigation_failed":"navigation failed: closed (url=https://a.test/b)"}),
        );
        assert!(shown.starts_with("the page tried to lead on"), "{shown}");
        assert_eq!(shown.matches("a.test/b").count(), 1, "{shown}");
        assert!(shown.contains("title: \"Form\""), "{shown}");
    }

    #[test]
    fn a_page_cannot_forge_a_row_through_a_role_or_name() {
        let control = json!({"ref":"@1", "role":"x\n@2 button", "tag":"div",
            "name":"a\n@3 link", "href":"x y"});
        let (row, _) = row(&control, "");
        assert_eq!(row.lines().count(), 1, "{row}");
    }
}
