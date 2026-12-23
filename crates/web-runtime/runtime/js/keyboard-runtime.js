function greppyKbState() {
  if (!window.__greppyKb) {
    window.__greppyKb = {
      mods: { Shift: false, Control: false, Alt: false, Meta: false },
      pressed: Object.create(null),
    };
  }
  return window.__greppyKb;
}

function greppySmartKey(name) {
  if (name === "ControlOrMeta") {
    return /Mac|iPhone|iPad/.test(String(navigator.platform || "")) ? "Meta" : "Control";
  }
  return name;
}

function greppyLookupKey(name) {
  name = greppySmartKey(String(name));
  var special = {
    Enter: { key: "Enter", code: "Enter", keyCode: 13, location: 0, text: "\r", inputType: "insertLineBreak" },
    "\n": { key: "Enter", code: "Enter", keyCode: 13, location: 0, text: "\r", inputType: "insertLineBreak" },
    "\r": { key: "Enter", code: "Enter", keyCode: 13, location: 0, text: "\r", inputType: "insertLineBreak" },
    Shift: { key: "Shift", code: "ShiftLeft", keyCode: 16, location: 1 },
    ShiftLeft: { key: "Shift", code: "ShiftLeft", keyCode: 16, location: 1 },
    ShiftRight: { key: "Shift", code: "ShiftRight", keyCode: 16, location: 2 },
    Control: { key: "Control", code: "ControlLeft", keyCode: 17, location: 1 },
    ControlLeft: { key: "Control", code: "ControlLeft", keyCode: 17, location: 1 },
    ControlRight: { key: "Control", code: "ControlRight", keyCode: 17, location: 2 },
    Alt: { key: "Alt", code: "AltLeft", keyCode: 18, location: 1 },
    AltLeft: { key: "Alt", code: "AltLeft", keyCode: 18, location: 1 },
    AltRight: { key: "Alt", code: "AltRight", keyCode: 18, location: 2 },
    Meta: { key: "Meta", code: "MetaLeft", keyCode: 91, location: 1 },
    MetaLeft: { key: "Meta", code: "MetaLeft", keyCode: 91, location: 1 },
    MetaRight: { key: "Meta", code: "MetaRight", keyCode: 93, location: 2 },
    Backspace: { key: "Backspace", code: "Backspace", keyCode: 8, location: 0, inputType: "deleteContentBackward" },
    Delete: { key: "Delete", code: "Delete", keyCode: 46, location: 0, inputType: "deleteContentForward" },
    Tab: { key: "Tab", code: "Tab", keyCode: 9, location: 0 },
    Escape: { key: "Escape", code: "Escape", keyCode: 27, location: 0 },
    Space: { key: " ", code: "Space", keyCode: 32, location: 0, text: " " },
    " ": { key: " ", code: "Space", keyCode: 32, location: 0, text: " " },
    ArrowLeft: { key: "ArrowLeft", code: "ArrowLeft", keyCode: 37, location: 0 },
    ArrowUp: { key: "ArrowUp", code: "ArrowUp", keyCode: 38, location: 0 },
    ArrowRight: { key: "ArrowRight", code: "ArrowRight", keyCode: 39, location: 0 },
    ArrowDown: { key: "ArrowDown", code: "ArrowDown", keyCode: 40, location: 0 },
    Home: { key: "Home", code: "Home", keyCode: 36, location: 0 },
    End: { key: "End", code: "End", keyCode: 35, location: 0 },
    PageUp: { key: "PageUp", code: "PageUp", keyCode: 33, location: 0 },
    PageDown: { key: "PageDown", code: "PageDown", keyCode: 34, location: 0 },
    Insert: { key: "Insert", code: "Insert", keyCode: 45, location: 0 },
    "!": { key: "!", code: "Digit1", keyCode: 49, location: 0, text: "!" },
    "@": { key: "@", code: "Digit2", keyCode: 50, location: 0, text: "@" },
    "#": { key: "#", code: "Digit3", keyCode: 51, location: 0, text: "#" },
    $: { key: "$", code: "Digit4", keyCode: 52, location: 0, text: "$" },
    "%": { key: "%", code: "Digit5", keyCode: 53, location: 0, text: "%" },
    "^": { key: "^", code: "Digit6", keyCode: 54, location: 0, text: "^" },
    "&": { key: "&", code: "Digit7", keyCode: 55, location: 0, text: "&" },
    "*": { key: "*", code: "Digit8", keyCode: 56, location: 0, text: "*" },
    "(": { key: "(", code: "Digit9", keyCode: 57, location: 0, text: "(" },
    ")": { key: ")", code: "Digit0", keyCode: 48, location: 0, text: ")" },
    "-": { key: "-", code: "Minus", keyCode: 189, location: 0, text: "-" },
    _: { key: "_", code: "Minus", keyCode: 189, location: 0, text: "_" },
    "=": { key: "=", code: "Equal", keyCode: 187, location: 0, text: "=" },
    "+": { key: "+", code: "Equal", keyCode: 187, location: 0, text: "+" },
    "`": { key: "`", code: "Backquote", keyCode: 192, location: 0, text: "`" },
    "~": { key: "~", code: "Backquote", keyCode: 192, location: 0, text: "~" },
    "[": { key: "[", code: "BracketLeft", keyCode: 219, location: 0, text: "[" },
    "{": { key: "{", code: "BracketLeft", keyCode: 219, location: 0, text: "{" },
    "]": { key: "]", code: "BracketRight", keyCode: 221, location: 0, text: "]" },
    "}": { key: "}", code: "BracketRight", keyCode: 221, location: 0, text: "}" },
    "\\": { key: "\\", code: "Backslash", keyCode: 220, location: 0, text: "\\" },
    "|": { key: "|", code: "Backslash", keyCode: 220, location: 0, text: "|" },
    ";": { key: ";", code: "Semicolon", keyCode: 186, location: 0, text: ";" },
    ":": { key: ":", code: "Semicolon", keyCode: 186, location: 0, text: ":" },
    "'": { key: "'", code: "Quote", keyCode: 222, location: 0, text: "'" },
    '"': { key: '"', code: "Quote", keyCode: 222, location: 0, text: '"' },
    ",": { key: ",", code: "Comma", keyCode: 188, location: 0, text: "," },
    "<": { key: "<", code: "Comma", keyCode: 188, location: 0, text: "<" },
    ".": { key: ".", code: "Period", keyCode: 190, location: 0, text: "." },
    ">": { key: ">", code: "Period", keyCode: 190, location: 0, text: ">" },
    "/": { key: "/", code: "Slash", keyCode: 191, location: 0, text: "/" },
    "?": { key: "?", code: "Slash", keyCode: 191, location: 0, text: "?" },
  };
  if (special[name]) return Object.assign({}, special[name]);
  if (/^Key[A-Z]$/.test(name)) {
    var letter = name.charAt(3).toLowerCase();
    return {
      key: letter,
      code: name,
      keyCode: name.charCodeAt(3),
      location: 0,
      text: letter,
    };
  }
  if (/^Digit[0-9]$/.test(name)) {
    var digit = name.charAt(5);
    return { key: digit, code: name, keyCode: 48 + Number(digit), location: 0, text: digit };
  }
  if (name.length === 1) {
    var ch = name;
    if (ch >= "a" && ch <= "z") {
      return { key: ch, code: "Key" + ch.toUpperCase(), keyCode: ch.toUpperCase().charCodeAt(0), location: 0, text: ch };
    }
    if (ch >= "A" && ch <= "Z") {
      return { key: ch, code: "Key" + ch, keyCode: ch.charCodeAt(0), location: 0, text: ch };
    }
    if (ch >= "0" && ch <= "9") {
      return { key: ch, code: "Digit" + ch, keyCode: ch.charCodeAt(0), location: 0, text: ch };
    }
  }
  return null;
}

function greppyApplyShift(desc, shift) {
  if (!shift) return desc;
  if (desc.key.length === 1 && desc.key >= "a" && desc.key <= "z") {
    var up = desc.key.toUpperCase();
    return Object.assign({}, desc, { key: up, text: up });
  }
  return desc;
}

function greppyHasLayout(ch) {
  return greppyLookupKey(ch) !== null && (ch.length === 1 || ch === "Enter" || ch === "\n" || ch === "\r");
}

function greppyKeyEvent(el, type, desc, extra) {
  extra = extra || {};
  var state = greppyKbState();
  var cancelable = extra.cancelable !== false;
  var init = {
    key: desc.key,
    code: desc.code || "",
    keyCode: desc.keyCode || 0,
    which: desc.keyCode || 0,
    bubbles: true,
    cancelable: cancelable,
    shiftKey: !!state.mods.Shift,
    ctrlKey: !!state.mods.Control,
    altKey: !!state.mods.Alt,
    metaKey: !!state.mods.Meta,
    repeat: !!extra.repeat,
    location: desc.location || 0,
  };
  var event = new KeyboardEvent(type, init);
  greppyStamp(event, {
    key: init.key,
    code: init.code,
    keyCode: init.keyCode,
    which: init.which,
    cancelable: cancelable,
    shiftKey: init.shiftKey,
    ctrlKey: init.ctrlKey,
    altKey: init.altKey,
    metaKey: init.metaKey,
    location: init.location,
    repeat: init.repeat,
  });
  return el.dispatchEvent(event);
}

function greppyBeforeInput(el, inputType, data) {
  return el.dispatchEvent(greppyMakeInputEvent("beforeinput", true, inputType, data));
}

function greppyTextInput(el, data) {
  return el.dispatchEvent(greppyMakeInputEvent("textInput", true, null, data));
}

function greppyInput(el, inputType, data) {
  el.dispatchEvent(greppyMakeInputEvent("input", false, inputType, data));
}

var GREPPY_NO_TEXT = /^(button|submit|reset|image|file|checkbox|radio|color|range|hidden)$/;

function greppyInputType(el) {
  return greppyTag(el) === "input" ? String(el.type || "text").toLowerCase() : "";
}

function greppyEditable(el) {
  if (greppyRichEditor(el)) return true;
  var tag = greppyTag(el);
  if (tag !== "textarea" && (tag !== "input" || GREPPY_NO_TEXT.test(greppyInputType(el)))) return false;
  return !el.readOnly && !el.disabled;
}

// A number or date field shows "" for text that is no value yet, such as "-"
// or "2026-". What was typed so far is kept here until it is one.
function greppyTyped(el) {
  var draft = greppyKbState().draft;
  var value = String(el.value || "");
  return draft && draft.el === el && draft.shown === value ? draft.text : value;
}

function greppyWrite(el, text, caret) {
  greppySetValue(el, text);
  var shown = String(el.value || "");
  greppyKbState().draft = shown === text ? null : { el: el, text: text, shown: shown };
  try {
    el.setSelectionRange(caret, caret);
  } catch (_err) {}
}

function greppySelection(el, length) {
  var start = typeof el.selectionStart === "number" ? el.selectionStart : length;
  var end = typeof el.selectionEnd === "number" ? el.selectionEnd : start;
  return { start: start, end: end };
}

function greppyInsertChars(el, text) {
  var editor = greppyRichEditor(el);
  if (editor) {
    editor.textContent = String(editor.textContent || "") + text;
    return;
  }
  var value = greppyTyped(el);
  var at = greppySelection(el, value.length);
  var room = el.maxLength >= 0 ? el.maxLength - (value.length - (at.end - at.start)) : text.length;
  text = text.slice(0, Math.max(0, room));
  greppyWrite(el, value.slice(0, at.start) + text + value.slice(at.end), at.start + text.length);
}

function greppyDelete(el, forward) {
  var editor = greppyRichEditor(el);
  if (editor) {
    if (!forward) editor.textContent = String(editor.textContent || "").slice(0, -1);
    return;
  }
  var value = greppyTyped(el);
  var at = greppySelection(el, value.length);
  if (at.start === at.end) {
    if (forward) at.end = Math.min(value.length, at.end + 1);
    else at.start = Math.max(0, at.start - 1);
  }
  greppyWrite(el, value.slice(0, at.start) + value.slice(at.end), at.start);
}

function greppyMoveCaret(el, delta) {
  if (!el || typeof el.selectionStart !== "number") return;
  var start = el.selectionStart + delta;
  if (start < 0) start = 0;
  if (start > String(el.value || "").length) start = String(el.value || "").length;
  try {
    el.setSelectionRange(start, start);
  } catch (_err) {}
}

function greppyCommitInsert(el, text, inputType) {
  inputType = inputType || "insertText";
  if (!greppyBeforeInput(el, inputType, inputType === "insertText" ? text : null)) {
    return false;
  }
  if (text != null && text !== "") {
    if (!greppyTextInput(el, text)) return false;
  }
  greppyInsertChars(el, text || "");
  greppyInput(el, inputType, inputType === "insertText" ? text : null);
  return true;
}

// What Enter in a field does: it presses the default button of the form.
function greppyImplicitSubmit(el) {
  var form = el && (el.form || (el.closest && el.closest("form")));
  if (!form) return;
  var fields = form.elements || [];
  for (var i = 0; i < fields.length; i++) {
    if (String(fields[i].type || "").toLowerCase() === "submit") {
      if (!fields[i].disabled) fields[i].click();
      return;
    }
  }
  if (typeof form.requestSubmit === "function") {
    try { form.requestSubmit(); return; } catch (_err) {}
  }
  if (typeof form.submit === "function") {
    try { form.submit(); } catch (_err2) {}
  }
}

// Whether `key` on the focused element is a click: "Enter" acts on keydown,
// the space bar on keyup.
function greppyClicksWith(el, key) {
  var tag = greppyTag(el);
  var type = greppyInputType(el);
  if (tag === "button" || tag === "summary" || /^(button|submit|reset|image|file|color)$/.test(type)) return true;
  if (key === "Enter") return (tag === "a" || tag === "area") && el.hasAttribute("href");
  return type === "checkbox" || type === "radio";
}

function greppyMoveFocus(el, back) {
  var all = Array.prototype.filter.call(
    document.querySelectorAll("a[href],button,input,select,textarea,summary,iframe,[tabindex],[contenteditable]"),
    function (node) {
      return node.tabIndex >= 0 && !node.disabled && node.type !== "hidden"
        && node.getClientRects().length > 0 && getComputedStyle(node).visibility !== "hidden";
    }
  );
  // Positive numbers come first, in their order; the rest as in the document.
  all = all.map(function (node, index) { return { node: node, rank: node.tabIndex || Infinity, index: index }; })
    .sort(function (a, b) { return a.rank === b.rank ? a.index - b.index : a.rank - b.rank; })
    .map(function (entry) { return entry.node; });
  if (!all.length) return;
  var at = all.indexOf(el);
  var next = at < 0 ? (back ? all.length - 1 : 0) : (at + (back ? all.length - 1 : 1)) % all.length;
  all[next].focus();
  if (typeof all[next].select === "function") {
    try { all[next].select(); } catch (_err) {}
  }
}

function greppyScroll(key) {
  var page = Math.max(40, window.innerHeight * 0.9);
  var by = { ArrowDown: 40, ArrowUp: -40, PageDown: page, " ": page, PageUp: -page, End: 1e9, Home: -1e9 }[key];
  if (by) window.scrollBy(0, by);
}

function greppyDefaultAction(el, desc) {
  var mods = greppyKbState().mods;
  var command = mods.Control || mods.Alt || mods.Meta;
  var editable = greppyEditable(el);
  if (desc.inputType === "deleteContentBackward" || desc.inputType === "deleteContentForward") {
    if (!editable || !greppyBeforeInput(el, desc.inputType, null)) return;
    greppyDelete(el, desc.inputType === "deleteContentForward");
    greppyInput(el, desc.inputType, null);
    return;
  }
  if (desc.key === "Tab" && !command) {
    greppyMoveFocus(el, mods.Shift);
    return;
  }
  if (desc.key === "Enter") {
    // Script-dispatched keys have no default action, so it is done here.
    if (greppyClicksWith(el, "Enter")) {
      el.click();
      return;
    }
    if (!editable) {
      if (greppyInputType(el)) greppyImplicitSubmit(el);
      return;
    }
    if (!greppyBeforeInput(el, "insertLineBreak", null)) return;
    if (greppyTag(el) === "textarea" || greppyRichEditor(el)) {
      if (!greppyTextInput(el, "\n")) return;
      greppyInsertChars(el, "\n");
      greppyInput(el, "insertLineBreak", null);
      return;
    }
    greppyImplicitSubmit(el);
    return;
  }
  if ((mods.Control || mods.Meta) && desc.key.toLowerCase() === "a") {
    var editor = greppyRichEditor(el);
    try {
      if (typeof el.select === "function") el.select();
      else window.getSelection().selectAllChildren(editor || document.body);
    } catch (_err) {}
    return;
  }
  if (!editable) {
    if (!command && !(desc.key === " " && greppyClicksWith(el, " ")) && greppyTag(el) !== "select" && !greppyInputType(el)) {
      greppyScroll(desc.key);
    }
    return;
  }
  if (desc.key === "ArrowLeft") {
    greppyMoveCaret(el, -1);
    return;
  }
  if (desc.key === "ArrowRight") {
    greppyMoveCaret(el, 1);
    return;
  }
  if (desc.key === "Home" && typeof el.selectionStart === "number") {
    try { el.setSelectionRange(0, 0); } catch (_err) {}
    return;
  }
  if (desc.key === "End" && typeof el.selectionStart === "number") {
    var n = String(el.value || "").length;
    try { el.setSelectionRange(n, n); } catch (_err) {}
    return;
  }
  if (desc.text && !command) greppyCommitInsert(el, desc.text, "insertText");
}

function greppySplitChord(key) {
  var keys = [];
  var building = "";
  for (var i = 0; i < key.length; i++) {
    var ch = key.charAt(i);
    if (ch === "+" && building) {
      keys.push(building);
      building = "";
    } else {
      building += ch;
    }
  }
  keys.push(building);
  return keys;
}

function greppyDown(el, name) {
  var desc = greppyLookupKey(name);
  if (!desc) throw new Error('Unknown key: "' + name + '"');
  var state = greppyKbState();
  desc = greppyApplyShift(desc, state.mods.Shift);
  var repeat = !!state.pressed[desc.code];
  state.pressed[desc.code] = true;
  if (desc.key === "Shift" || desc.key === "Control" || desc.key === "Alt" || desc.key === "Meta") {
    state.mods[desc.key] = true;
  }
  if (!greppyKeyEvent(el, "keydown", desc, { repeat: repeat })) {
    return desc;
  }
  if (desc.key === " ") state.space = el;
  if (desc.text || desc.inputType === "insertLineBreak") {
    var kp = Object.assign({}, desc, { keyCode: desc.text ? desc.text.charCodeAt(0) : desc.keyCode });
    if (desc.key === "Enter") kp.keyCode = 13;
    if (desc.key.length === 1 && desc.key >= "A" && desc.key <= "Z") kp.keyCode = desc.keyCode;
    if (!greppyKeyEvent(el, "keypress", kp, { repeat: repeat })) {
      return desc;
    }
  }
  greppyDefaultAction(el, desc);
  return desc;
}

function greppyUp(el, name) {
  var desc = greppyLookupKey(name);
  if (!desc) throw new Error('Unknown key: "' + name + '"');
  var state = greppyKbState();
  desc = greppyApplyShift(desc, state.mods.Shift);
  if (desc.key === "Shift" || desc.key === "Control" || desc.key === "Alt" || desc.key === "Meta") {
    state.mods[desc.key] = false;
  }
  delete state.pressed[desc.code];
  if (greppyKeyEvent(el, "keyup", desc, {}) && desc.key === " " && state.space === el && greppyClicksWith(el, " ")) {
    el.click();
  }
  if (desc.key === " ") state.space = null;
  return desc;
}

function greppyPress(el, chord) {
  var tokens = greppySplitChord(String(chord));
  var key = tokens[tokens.length - 1];
  for (var i = 0; i < tokens.length - 1; i++) greppyDown(el, tokens[i]);
  greppyDown(el, key);
  greppyUp(greppyActive(), key);
  for (var j = tokens.length - 2; j >= 0; j--) greppyUp(el, tokens[j]);
}

function greppyInsertText(el, text) {
  if (!greppyEditable(el)) return;
  greppyCommitInsert(el, String(text), "insertText");
}

function greppyType(el, text) {
  var chars = String(text);
  for (var i = 0; i < chars.length; i++) {
    var ch = chars.charAt(i);
    // Fields for a code move on to the next one by themselves.
    if (i > 0 && greppyActive() !== document.body) el = greppyActive();
    if (greppyLookupKey(ch) && ch.length === 1) {
      greppyPress(el, ch);
    } else {
      greppyInsertText(el, ch);
    }
  }
}

function greppyActive() {
  // Focus inside a component or frame shows on its host first.
  var el = document.activeElement;
  for (var depth = 0; el && depth < 16; depth++) {
    var inside = el.shadowRoot;
    if (!inside && el.tagName === "IFRAME") {
      try { inside = el.contentDocument; } catch (_err) {}
    }
    if (!inside || !inside.activeElement || inside.activeElement === inside.body) break;
    el = inside.activeElement;
  }
  return el || document.body;
}
