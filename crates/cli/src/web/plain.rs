//! Command lines that clap refuses although they can only mean one thing.
//! Every word is kept, so nothing is guessed away; whatever is ambiguous
//! still ends in the refusal.

use std::ffi::OsString;

/// Verbs whose one operand is the element or text itself.
const ONE_TARGET: [&str; 8] = [
    "click", "hover", "clear", "check", "uncheck", "observe", "wait", "assert",
];

/// A whole refused command line as it was meant, options before `web` included.
pub(crate) fn argv_as_meant(argv: &[OsString]) -> Option<Vec<OsString>> {
    let command = crate::passthrough::grep_passthrough_args(argv);
    let words = command
        .iter()
        .skip(1)
        .map(|word| word.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    let mut full = argv[..=argv.len() - command.len()].to_vec();
    full.extend(meant(&words)?.into_iter().map(OsString::from));
    Some(full)
}

/// The words of `greppy web …` as they were meant, if they were not already
/// written that way.
pub(crate) fn meant(words: &[String]) -> Option<Vec<String>> {
    if let Some(split) = split_command(words) {
        return Some(meant(&split).unwrap_or(split));
    }
    if words.first().is_some_and(|verb| verb != "do") && words.iter().any(|word| word == "::") {
        // `web goto URL :: observe`
        let mut chain = vec!["do".to_owned()];
        chain.extend_from_slice(words);
        return Some(chain);
    }
    if let Some(chain) = several_pages(words) {
        return Some(chain);
    }
    // `web expand CURSOR`, `web next CURSOR`, `web result CURSOR`: the rest of
    // an answer, by the name other commands have for it.
    let cursor = |at: usize| {
        words
            .get(at)
            .is_some_and(|word| super::view::is_cursor(word))
    };
    if matches!(
        words.first().map(String::as_str),
        Some("expand" | "next" | "result")
    ) && cursor(1)
    {
        let mut rest = vec!["result".to_owned(), "next".to_owned()];
        rest.extend_from_slice(&words[1..]);
        return Some(rest);
    }
    if words.first().is_some_and(|verb| verb == "tabs") {
        let mut tab = vec!["tab".to_owned()];
        tab.extend_from_slice(&words[1..]);
        return Some(meant(&tab).unwrap_or(tab));
    }
    let whole = match words.first().map(String::as_str) {
        Some("stop") => Some("runtime"),
        Some("close") => Some("session"),
        _ => None,
    };
    if let Some(noun) = whole {
        let mut step = vec![noun.to_owned()];
        step.extend_from_slice(words);
        return Some(step);
    }
    let bare_tab = words.first().is_some_and(|verb| verb == "tab")
        && words.get(1).is_none_or(|word| word.starts_with("--"));
    if bare_tab {
        let mut list = words.to_vec();
        list.insert(1, "list".to_owned());
        return Some(list);
    }
    step_as_meant(words)
}

/// One command, alone or as a step of a chain.
pub(super) fn step_as_meant(step: &[String]) -> Option<Vec<String>> {
    if let Some(split) = split_command(step) {
        return Some(step_as_meant(&split).unwrap_or(split));
    }
    by_another_name(step).or_else(|| joined_text(step))
}

/// `web "open URL"`: the command and its operands arrived as one word.
fn split_command(words: &[String]) -> Option<Vec<String>> {
    let (verb, rest) = words.first()?.trim().split_once(char::is_whitespace)?;
    if !verb.chars().all(|c| c.is_ascii_lowercase() || c == '-') || verb.is_empty() {
        return None;
    }
    let mut split = vec![verb.to_owned()];
    if matches!(verb, "js" | "eval" | "evaluate") {
        // Its quotes and blanks belong to the script.
        split.push(rest.trim().to_owned());
    } else {
        split.extend(unquoted(rest)?);
    }
    split.extend_from_slice(&words[1..]);
    Some(split)
}

/// The words of a line, without the quotes around them.
fn unquoted(line: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word: Option<String> = None;
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => word.get_or_insert_default().push(c),
            None if c.is_whitespace() => words.extend(word.take()),
            // An apostrophe within a word is one.
            None if matches!(c, '"' | '\'')
                && word.as_ref().is_none_or(|word| word.ends_with('=')) =>
            {
                quote = Some(c);
                word.get_or_insert_default();
            }
            None => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    quote.is_none().then_some(words)
}

/// `web read URL URL`: the pages one after the other.
fn several_pages(words: &[String]) -> Option<Vec<String>> {
    let verb = words.first()?;
    if !matches!(verb.as_str(), "read" | "open" | "goto") {
        return None;
    }
    let pages = words[1..]
        .iter()
        .take_while(|word| is_address(word))
        .count();
    let (pages, options) = words[1..].split_at(pages);
    if pages.len() < 2 || options.first().is_some_and(|word| !word.starts_with("--")) {
        return None;
    }
    let mut chain = vec!["do".to_owned()];
    for (at, page) in pages.iter().enumerate() {
        if at > 0 {
            chain.push("::".to_owned());
        }
        chain.extend([verb.clone(), page.clone()]);
        chain.extend_from_slice(options);
    }
    Some(chain)
}

fn is_address(word: &str) -> bool {
    word.starts_with("https://") || word.starts_with("http://")
}

/// The names other browser tools have for a command.
fn by_another_name(step: &[String]) -> Option<Vec<String>> {
    let (verb, rest) = step.split_first()?;
    let alone = rest.first().is_none_or(|word| word.starts_with("--"));
    let address = rest.first().is_some_and(|word| is_address(word));
    let command: &[&str] = match verb.as_str() {
        "eval" | "evaluate" if !alone => &["js"],
        "title" if alone => &["js", "document.title"],
        "url" if alone => &["js", "location.href"],
        "links" if alone => &["extract", "css=a", "--fields", "text,href"],
        "text" if alone => &["observe", "--format", "text"],
        "text" | "get" | "fetch" if address => &["read"],
        "snapshot" | "view" => &["observe"],
        "html" | "content" => &["dom", "html"],
        "navigate" | "visit" | "go" if address => &["open"],
        "key" | "keypress" if !alone => &["press"],
        "sleep" if rest.first().is_some_and(|time| is_number(time)) => {
            let mut pause = vec!["wait".to_owned(), format!("{}s", rest[0])];
            pause.extend_from_slice(&rest[1..]);
            return Some(pause);
        }
        "sleep" if !alone => &["wait"],
        "screenshot" if rest.first().is_some_and(|word| word.ends_with(".png")) => {
            &["screenshot", "--output"]
        }
        _ => return None,
    };
    let mut meant: Vec<String> = command.iter().map(|&word| word.to_owned()).collect();
    meant.extend_from_slice(rest);
    Some(meant)
}

fn is_number(word: &str) -> bool {
    !word.is_empty() && word.chars().all(|c| c.is_ascii_digit())
}

/// `click text=Alle ablehnen`, `fill @12 Turck GmbH`, `find Turck GmbH`: the
/// text goes on until the next option.
fn joined_text(step: &[String]) -> Option<Vec<String>> {
    let start = match step.first()?.as_str() {
        "find" | "extract" => 1,
        "fill" | "type" => {
            let target = step.get(1)?;
            if !["@", "#", "css=", "id="]
                .iter()
                .any(|kind| target.starts_with(kind))
            {
                return None;
            }
            2
        }
        verb if ONE_TARGET.contains(&verb) => step.iter().position(|word| is_text_query(word))?,
        _ => return None,
    };
    if step.get(start)?.starts_with('-') {
        return None;
    }
    let more = step[start + 1..]
        .iter()
        .take_while(|word| !word.starts_with('-'))
        .count();
    let end = start + 1 + more;
    // A second query beside the first is not part of its text.
    let value = matches!(step[0].as_str(), "fill" | "type");
    let query = |word: &String| word.contains(['=', '~', '@']);
    if more == 0 || (!value && step[start + 1..end].iter().any(query)) {
        return None;
    }
    let mut joined = step[..start].to_vec();
    joined.push(step[start..end].join(" "));
    joined.extend_from_slice(&step[end..]);
    Some(joined)
}

fn is_text_query(word: &str) -> bool {
    ["text=", "text~", "label="]
        .iter()
        .any(|kind| word.len() > kind.len() && word.starts_with(kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split(' ').map(str::to_owned).collect()
    }

    #[test]
    fn a_value_of_several_words_needs_no_quotes() {
        for (line, joined) in [
            (
                "fill @18 TURCK GmbH --session s",
                vec!["fill", "@18", "TURCK GmbH", "--session", "s"],
            ),
            ("type css=#q a b@c", vec!["type", "css=#q", "a b@c"]),
            ("find TURCK GmbH", vec!["find", "TURCK GmbH"]),
        ] {
            assert_eq!(joined_text(&words(line)).unwrap(), joined, "{line}");
        }
        // Where the target ends is not known.
        assert_eq!(joined_text(&words("fill label=Firma Name Turck")), None);
        assert_eq!(joined_text(&words("fill @18 TURCK")), None);
    }

    #[test]
    fn a_whole_command_in_one_word_is_split() {
        let one = |line: &str| meant(&[line.to_owned()]);
        assert_eq!(
            one("open https://a.example --json"),
            Some(words("open https://a.example --json"))
        );
        assert_eq!(
            one("click text=Alle ablehnen").unwrap(),
            ["click", "text=Alle ablehnen"]
        );
        assert_eq!(
            one("fill @3 'Turck GmbH'").unwrap(),
            ["fill", "@3", "Turck GmbH"]
        );
        assert_eq!(
            one("eval document.querySelector('a b')").unwrap(),
            ["js", "document.querySelector('a b')"]
        );
        assert_eq!(
            one("find O'Reilly Media").unwrap(),
            ["find", "O'Reilly Media"]
        );
        assert_eq!(one("https://a.example b"), None);
        assert_eq!(one("fill @3 'Turck"), None);
    }

    #[test]
    fn several_addresses_are_several_steps() {
        assert_eq!(
            meant(&words("read https://a.example https://b.example --json")),
            Some(words(
                "do read https://a.example --json :: read https://b.example --json"
            ))
        );
        assert_eq!(meant(&words("read https://a.example --json")), None);
        assert_eq!(
            meant(&words("open https://a.example https://b.example c")),
            None
        );
    }

    #[test]
    fn commands_have_the_names_other_tools_use() {
        for (line, command) in [
            ("evaluate document.title", "js document.title"),
            ("title --session s", "js document.title --session s"),
            ("url", "js location.href"),
            ("links", "extract css=a --fields text,href"),
            ("text", "observe --format text"),
            ("text https://a.example", "read https://a.example"),
            ("snapshot", "observe"),
            ("html css=#a", "dom html css=#a"),
            ("navigate https://a.example", "open https://a.example"),
            ("key Escape", "press Escape"),
            ("sleep 2", "wait 2s"),
            ("sleep 500ms", "wait 500ms"),
            ("screenshot x.png", "screenshot --output x.png"),
        ] {
            assert_eq!(meant(&words(line)), Some(words(command)), "{line}");
        }
        for line in ["eval", "sleep", "get login", "screenshot now", "download x"] {
            assert_eq!(meant(&words(line)), None, "{line}");
        }
    }

    #[test]
    fn steps_need_no_do_in_front() {
        assert_eq!(
            meant(&words("goto https://a.example :: observe")),
            Some(words("do goto https://a.example :: observe"))
        );
        assert_eq!(meant(&words("do goto https://a.example :: observe")), None);
    }

    #[test]
    fn the_rest_of_an_answer_has_several_names() {
        for verb in ["expand", "next", "result"] {
            assert_eq!(
                meant(&words(&format!(
                    "{verb} view1:c67ffc86a2b1299c:8010 --session s"
                ))),
                Some(words("result next view1:c67ffc86a2b1299c:8010 --session s"))
            );
        }
        assert_eq!(meant(&words("expand 12")), None);
        assert_eq!(meant(&words("tabs --json")), Some(words("tab list --json")));
        assert_eq!(meant(&words("tabs close t2")), Some(words("tab close t2")));
        assert_eq!(meant(&words("stop")), Some(words("runtime stop")));
        assert_eq!(
            meant(&words("close --json")),
            Some(words("session close --json"))
        );
    }

    #[test]
    fn options_before_the_command_stay_in_place() {
        let argv: Vec<OsString> = words("greppy --root /r web tab")
            .into_iter()
            .map(OsString::from)
            .collect();
        assert_eq!(
            argv_as_meant(&argv).unwrap().join(" ".as_ref()),
            "greppy --root /r web tab list"
        );
    }

    #[test]
    fn tab_alone_lists_the_tabs() {
        assert_eq!(meant(&words("tab")), Some(words("tab list")));
        assert_eq!(meant(&words("tab --json")), Some(words("tab list --json")));
        assert_eq!(meant(&words("tab close")), None);
    }

    #[test]
    fn unquoted_text_goes_on_until_the_next_option() {
        let joined = meant(&words("click text=Alle ablehnen --session s1")).unwrap();
        assert_eq!(joined, ["click", "text=Alle ablehnen", "--session", "s1"]);
        // Two operands, a second query or no text query: still refused.
        for line in [
            "fill text=Name Hans Turck",
            "click text=OK css=#b",
            "click text=OK @12",
            "click button OK",
            "session close selected-session --unknown=other",
        ] {
            assert_eq!(meant(&words(line)), None, "{line}");
        }
    }
}
