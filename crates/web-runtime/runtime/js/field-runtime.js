// Writing into form fields the way a person does. Shared by fill and typing.

// Frameworks shadow `value` on the element to notice what they wrote
// themselves, and ignore an input event for a value that came through there.
// The setter of the prototype is what a keystroke uses.
function greppySetValue(el, value) {
  for (var proto = Object.getPrototypeOf(el); proto; proto = Object.getPrototypeOf(proto)) {
    var own = Object.getOwnPropertyDescriptor(proto, "value");
    if (own && own.set) {
      own.set.call(el, value);
      return;
    }
  }
  el.value = value;
}

function greppyTag(el) {
  return String((el && el.tagName) || "").toLowerCase();
}

// An editor made of ordinary elements instead of a form field.
function greppyRichEditor(el) {
  if (!el || !el.closest || /^(input|textarea|select)$/.test(greppyTag(el))) return null;
  var host = el.closest("[contenteditable]");
  return host && host.getAttribute("contenteditable") !== "false" ? host : null;
}

function greppyMakeInputEvent(type, cancelable, inputType, data) {
  var event = null;
  var inits = [
    { bubbles: true, cancelable: cancelable, inputType: inputType, data: data },
    { bubbles: true, cancelable: cancelable, data: data },
    { bubbles: true, cancelable: cancelable },
  ];
  if (typeof InputEvent === "function") {
    for (var i = 0; i < inits.length && !event; i++) {
      try {
        event = new InputEvent(type, inits[i]);
      } catch (_err) {}
    }
  }
  if (!event) {
    event = new Event(type, { bubbles: true, cancelable: cancelable });
  }
  var stamp = { cancelable: cancelable };
  if (inputType != null) stamp.inputType = inputType;
  if (data !== undefined) stamp.data = data;
  greppyStamp(event, stamp);
  return event;
}

function greppyStamp(event, props) {
  var names = Object.keys(props);
  for (var i = 0; i < names.length; i++) {
    (function (name, value) {
      if (value === undefined) return;
      try {
        if (event[name] !== value) {
          Object.defineProperty(event, name, {
            configurable: true,
            get: function () { return value; },
          });
        }
      } catch (_err) {}
    })(names[i], props[names[i]]);
  }
}

// The field meant by a label or by a box around exactly one field.
function greppyFieldOf(el) {
  if (/^(input|textarea|select)$/.test(greppyTag(el)) || greppyRichEditor(el)) return el;
  if (greppyTag(el) === "label" && el.control) return el.control;
  var inside = el.querySelectorAll("input:not([type=hidden]),textarea,select,[contenteditable]");
  return inside.length === 1 ? inside[0] : null;
}

function greppyFill(target, value) {
  var el = greppyFieldOf(target);
  var type = el && greppyTag(el) === "input" ? String(el.type) : "";
  if (!el || /^(button|submit|reset|image|file|checkbox|radio)$/.test(type)) {
    throw new Error("INVALID_FILL_TARGET: " + greppyTag(target) + (type && " of type " + type)
      + " takes no text; use the input, textarea or editor itself");
  }
  el.focus();
  var editor = greppyRichEditor(el);
  if (editor) {
    try { window.getSelection().selectAllChildren(editor); } catch (_err) {}
    // An editor with its own document model inserts the text itself.
    if (editor.dispatchEvent(greppyMakeInputEvent("beforeinput", true, "insertText", value))) {
      editor.textContent = value;
      editor.dispatchEvent(greppyMakeInputEvent("input", false, "insertText", value));
    }
    return true;
  }
  greppySetValue(el, value);
  el.dispatchEvent(greppyMakeInputEvent("input", false, "insertText", value));
  el.dispatchEvent(new Event("change", { bubbles: true }));
  return true;
}
