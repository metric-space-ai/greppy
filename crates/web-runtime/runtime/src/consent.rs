//! Questions about cookies: what refuses them. Nothing here ever agrees.

use serde_json::Value;

/// Words that say a dialog asks for consent.
const SUBJECT: &[&str] = &[
    "cookie",
    "consent",
    "einwillig",
    "zustimm",
    "datenschutz",
    "privacy",
    "personal data",
    "données personnelles",
    "privacidad",
    "privacidade",
    "riservatezza",
];

const REFUSE: &[&str] = &[
    "ablehnen",
    "verweigern",
    "reject",
    "decline",
    "deny",
    "refuse",
    "refuser",
    "rifiuta",
    "rechazar",
    "rechazarlas",
    "weigeren",
    "afwijzen",
    "rejeitar",
    "recusar",
    "odrzuć",
    "odmítnout",
    "avvisa",
    "afvis",
    "avvis",
];

/// "Nicht notwendige ablehnen": what is refused is all that can be.
const NOT_NEEDED: &[&str] = &[
    "nicht",
    "technisch",
    "non",
    "not",
    "optionale",
    "optionalen",
    "optional",
    "non-essential",
    "nonessential",
    "non-necessary",
    "unnecessary",
    "zusätzliche",
];

/// What takes the choice as it is.
const SAVE: &[&str] = &[
    "auswahl speichern",
    "auswahl bestätigen",
    "auswahl übernehmen",
    "einstellungen speichern",
    "meine auswahl speichern",
    "meine auswahl bestätigen",
    "speichern",
    "save selection",
    "save settings",
    "save preferences",
    "save choices",
    "save my choices",
    "save",
    "confirm selection",
    "confirm my choices",
    "confirm choices",
    "enregistrer mes choix",
    "enregistrer",
    "confirmer mes choix",
];

const ONLY: &[&str] = &["nur", "only", "just", "uniquement", "solo", "alleen"];

const NECESSARY: &[&str] = &[
    "notwendige",
    "notwendigen",
    "notwendiges",
    "erforderliche",
    "erforderlichen",
    "erforderliches",
    "essenzielle",
    "essenziellen",
    "essenzielles",
    "essentielle",
    "essentiellen",
    "necessary",
    "essential",
    "required",
    "nécessaires",
    "essentiels",
    "necessari",
    "necesarias",
    "noodzakelijke",
];

/// What may stand beside them without a change of the meaning. "Reject and
/// subscribe" has a word that is not among them.
const FILLER: &[&str] = &[
    "alle",
    "alles",
    "all",
    "cookies",
    "cookie",
    "optionale",
    "optionalen",
    "optional",
    "non-essential",
    "nonessential",
    "tout",
    "tous",
    "les",
    "tutto",
    "tutti",
    "todo",
    "todas",
    "todos",
    "tudo",
    "wszystkie",
    "wszystko",
    "vše",
    "alla",
    "i",
];

const WITH_NECESSARY: &[&str] = &[
    "technisch",
    "technically",
    "strictly",
    "unbedingt",
    "accept",
    "allow",
    "use",
    "akzeptieren",
    "zulassen",
    "erlauben",
    "verwenden",
    "annehmen",
    "accepter",
];

const WITHOUT_CONSENT: &[&str] = &[
    "weiter ohne einwilligung",
    "weiter ohne zustimmung",
    "ohne einwilligung fortfahren",
    "ohne zustimmung fortfahren",
    "continue without accepting",
    "continue without consent",
    "continuer sans accepter",
    "continua senza accettare",
    "continuar sin aceptar",
];

/// Whether a control with this name refuses the question, all of it at once.
pub(crate) fn is_refusal(name: &str) -> bool {
    if name.chars().count() > 80 {
        return false;
    }
    let lower = name.to_lowercase();
    let words: Vec<&str> = lower
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|word| !word.is_empty())
        .collect();
    let has = |list: &[&str]| words.iter().any(|word| list.contains(word));
    let only = |lists: &[&[&str]]| {
        words
            .iter()
            .all(|word| lists.iter().any(|list| list.contains(word)))
    };
    WITHOUT_CONSENT.contains(&words.join(" ").as_str())
        || (has(REFUSE) && only(&[REFUSE, FILLER]))
        || (has(REFUSE)
            && has(NOT_NEEDED)
            && only(&[REFUSE, NOT_NEEDED, NECESSARY, WITH_NECESSARY, FILLER]))
        || (has(ONLY) && has(NECESSARY) && only(&[ONLY, NECESSARY, WITH_NECESSARY, FILLER]))
}

/// Whether a click on this target was meant to refuse. A text target reaches
/// the runtime as an anchored expression.
pub(crate) fn is_refusal_target(selector: &Value) -> bool {
    matches!(selector["type"].as_str(), Some("text" | "role"))
        && ["value", "name"].iter().any(|key| {
            selector[*key].as_str().is_some_and(|value| {
                is_refusal(&value.replace(r"\s+", " ").replace(['^', '$', '\\'], ""))
            })
        })
}

/// Whether the question is a page of its own, which leads to the one asked for.
pub(crate) fn is_consent_page(state: &Value) -> bool {
    host(state).is_some_and(|host| host.starts_with("consent."))
}

pub(crate) fn host(state: &Value) -> Option<String> {
    let url = url::Url::parse(state["url"].as_str()?).ok()?;
    url.host_str().map(str::to_owned)
}

/// The control that refuses the question which covers the page: its reference
/// and its name.
pub(crate) fn refusal(state: &Value) -> Option<(u64, String)> {
    let scope = &state["working_scope"];
    let text = |key: &str| scope[key].as_str().unwrap_or_default().to_lowercase();
    let about = [text("name"), text("text")];
    let covers = scope["kind"] == "modal"
        && SUBJECT
            .iter()
            .any(|word| about.iter().any(|text| text.contains(word)));
    let address = state["url"].as_str().unwrap_or_default();
    if !covers && !is_consent_page(state) {
        return None;
    }
    let within = scope["actionable_refs"].as_array();
    let here = |url: &str| url.split('#').next().map(str::to_owned);
    let controls = state["actionables"].as_array()?;
    let is_inside = |control: &Value| !covers || within.is_some_and(|its| its.contains(&control["ref"]));
    let choices: Vec<&Value> = controls
        .iter()
        .filter(|control| {
            matches!(control["role"].as_str(), Some("checkbox" | "switch"))
                && control["disabled"] != true
                && is_inside(control)
        })
        .collect();
    // With nothing chosen, to save the choice refuses all of it. One of several
    // answers, a list or a slider always has something chosen.
    let is_open = |control: &Value| {
        matches!(
            control["role"].as_str(),
            Some("radio" | "menuitemradio" | "combobox" | "listbox" | "option" | "slider" | "spinbutton")
        ) && is_inside(control)
    };
    let nothing_is_chosen = !choices.is_empty()
        && choices.iter().all(|control| control["checked"] == false)
        && !controls.iter().any(is_open);
    let saves = |name: &str| {
        let name = name.to_lowercase();
        nothing_is_chosen && SAVE.contains(&name.split_whitespace().collect::<Vec<_>>().join(" ").as_str())
    };
    let find = |wanted: &dyn Fn(&str) -> bool| controls.iter().find_map(|control| {
        let name = control["name"].as_str()?;
        let reference = control["ref"].as_str()?;
        let is_button = match control["role"].as_str()? {
            "button" => true,
            "link" => control["href"]
                .as_str()
                .is_some_and(|url| here(url) == here(address)),
            _ => false,
        };
        (is_button && is_inside(control) && control["disabled"] != true && wanted(name))
            .then(|| Some((reference.strip_prefix('@')?.parse().ok()?, name.to_owned())))?
    });
    find(&is_refusal).or_else(|| find(&saves))
}

/// Asked of the button that saves a choice: whether the page has anything
/// chosen around it, seen or not. Sites hide the real boxes behind drawn ones.
pub(crate) const NOTHING_CHOSEN_JS: &str = r#"
  const up = (el) => el.parentElement || (el.getRootNode() || {}).host || null;
  let around = nodes[0];
  for (let el = nodes[0]; el; el = up(el)) {
    if (el.matches('dialog, [role=dialog], [role=alertdialog], [aria-modal=true]')) { around = el; break; }
    around = el;
  }
  const chosen = (root) => [...root.querySelectorAll('*')].some((el) => {
    if (el.shadowRoot && chosen(el.shadowRoot)) return true;
    const role = el.getAttribute('role');
    if (el.matches('select, input[type=range], input[type=radio]')) return !el.disabled;
    if (['radio', 'combobox', 'listbox', 'slider'].includes(role)) return true;
    if (el.disabled || el.getAttribute('aria-disabled') === 'true') return false;
    if (el.matches('input[type=checkbox]')) return el.checked;
    return ['checkbox', 'switch'].includes(role) && el.getAttribute('aria-checked') !== 'false';
  });
  return !(around.shadowRoot && chosen(around.shadowRoot)) && !chosen(around);
"#;

/// What a dialog over the page looks like, or nothing without one. As long as
/// it stays the same, a click in it has not shown its effect yet.
pub(crate) fn dialog_mark(state: &Value) -> Option<String> {
    let scope = &state["working_scope"];
    if scope["kind"] != "modal" {
        return None;
    }
    let its = scope["actionable_refs"].as_array();
    let mut mark = scope["text"].as_str().unwrap_or_default().to_owned();
    for control in state["actionables"].as_array().into_iter().flatten() {
        if its.is_some_and(|its| its.contains(&control["ref"])) {
            for key in [
                "name", "checked", "selected", "expanded", "disabled", "value",
            ] {
                mark.push_str(&format!("\u{1}{}", control[key]));
            }
        }
    }
    Some(mark)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_plain_refusal_is_one() {
        for name in [
            "Alles ablehnen",
            "Alle ablehnen",
            "Alle Cookies ablehnen",
            "ABLEHNEN",
            "Reject all",
            "Decline",
            "Only technically necessary cookies",
            "Nur notwendige Cookies akzeptieren",
            "Nur Notwendiges",
            "Tout refuser",
            "Rifiuta tutti",
            "Rechazar todo",
            "Continue without accepting →",
            "Nur essenzielle Cookies",
            "Use necessary cookies only",
            "Nicht notwendige Cookies ablehnen",
            "Reject non-essential cookies",
            "Optionale Cookies ablehnen",
        ] {
            assert!(is_refusal(name), "{name}");
        }
        for name in [
            "Alle akzeptieren",
            "Accept all",
            "Einstellungen",
            "Ablehnen und bezahlen",
            "Reject and subscribe",
            "Notwendige Cookies",
            "Reject order 12",
            "Notwendige Cookies ablehnen",
            "Auswahl speichern",
            "",
            "Cookies",
            "Manage or reject cookies",
            "Only accept all cookies",
        ] {
            assert!(!is_refusal(name), "{name}");
        }
        let text = |value: &str| json!({ "type": "text", "value": value, "flags": "i" });
        assert!(is_refusal_target(&text(r"^alle\s+ablehnen$")));
        assert!(!is_refusal_target(&text("^alle akzeptieren$")));
        assert!(!is_refusal_target(
            &json!({ "type": "css", "value": "ablehnen" })
        ));
    }

    fn page(text: &str, controls: Value) -> Value {
        let refs: Vec<Value> = controls
            .as_array()
            .unwrap()
            .iter()
            .filter(|control| control["behind"] != true)
            .map(|control| control["ref"].clone())
            .collect();
        json!({
            "url": "https://a.example/firm",
            "working_scope": { "kind": "modal", "text": text, "actionable_refs": refs },
            "actionables": controls,
        })
    }

    #[test]
    fn the_question_has_to_cover_the_page() {
        let controls = json!([
            { "ref": "@3", "role": "button", "name": "Alle akzeptieren" },
            { "ref": "@4", "role": "link", "name": "Alles ablehnen", "href": "https://a.example/firm#" },
        ]);
        let mut state = page("Wir nutzen Cookies.", controls.clone());
        assert_eq!(refusal(&state), Some((4, "Alles ablehnen".into())));
        state["working_scope"]["kind"] = json!("document");
        assert_eq!(refusal(&state), None);
        state["url"] = json!("https://consent.google.com/m?continue=x");
        state["actionables"][1]["role"] = json!("button");
        assert_eq!(refusal(&state), Some((4, "Alles ablehnen".into())));
        // Another dialog with such a button is none of our business.
        assert_eq!(refusal(&page("Max möchte dir folgen.", controls)), None);
        let elsewhere = json!([
            { "ref": "@5", "role": "link", "name": "Ablehnen", "href": "https://b.example/pay" },
            { "ref": "@6", "role": "button", "name": "Ablehnen", "disabled": true },
            { "ref": "@7", "role": "button", "name": "Ablehnen", "behind": true },
        ]);
        assert_eq!(refusal(&page("Cookies", elsewhere)), None);
    }

    #[test]
    fn to_save_a_choice_of_nothing_refuses() {
        let choice = |marketing: Value| {
            page(
                "Privacy settings",
                json!([
                    { "ref": "@1", "role": "switch", "name": "Essential", "checked": true, "disabled": true },
                    { "ref": "@2", "role": "switch", "name": "Marketing", "checked": marketing },
                    { "ref": "@3", "role": "button", "name": "Save selection" },
                    { "ref": "@4", "role": "button", "name": "Accept all" },
                ]),
            )
        };
        assert_eq!(refusal(&choice(json!(false))), Some((3, "Save selection".into())));
        assert_eq!(refusal(&choice(json!(true))), None);
        assert_eq!(refusal(&choice(Value::Null)), None);
        // What is already chosen may agree to everything.
        for (role, checked) in [("radio", json!(true)), ("radio", json!(false)), ("combobox", Value::Null)] {
            let mut state = choice(json!(false));
            let more = json!({ "ref": "@5", "role": role, "name": "All cookies", "checked": checked });
            state["actionables"].as_array_mut().unwrap().push(more);
            state["working_scope"]["actionable_refs"].as_array_mut().unwrap().push(json!("@5"));
            assert_eq!(refusal(&state), None, "{role}");
        }
        let mut without = choice(json!(false));
        without["actionables"].as_array_mut().unwrap().remove(1);
        assert_eq!(refusal(&without), None);
    }

    #[test]
    fn a_dialog_is_the_same_until_something_in_it_changes() {
        let mut state = page(
            "Cookies",
            json!([
                { "ref": "@1", "role": "checkbox", "name": "Marketing", "checked": false },
            ]),
        );
        let mark = dialog_mark(&state);
        assert!(mark.is_some());
        state["actionables"][0]["checked"] = json!(true);
        assert_ne!(dialog_mark(&state), mark);
        state["working_scope"]["kind"] = json!("document");
        assert_eq!(dialog_mark(&state), None);
    }
}
