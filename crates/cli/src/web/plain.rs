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
    if words.first().is_some_and(|verb| verb != "do") && words.iter().any(|word| word == "::") {
        // `web goto URL :: observe`
        let mut chain = vec!["do".to_owned()];
        chain.extend_from_slice(words);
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
    joined_text(words)
}

/// `click text=Alle ablehnen`, `fill @12 Turck GmbH`, `find Turck GmbH`: the
/// text goes on until the next option.
pub(super) fn joined_text(step: &[String]) -> Option<Vec<String>> {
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
