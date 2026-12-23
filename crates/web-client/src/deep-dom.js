// What a person sees as one page can be several trees: open shadow trees of
// web components and frames of the same origin. These helpers walk them as one.

// The tree an element shows in place of its children, or null.
function greppyInside(node) {
  if (node.shadowRoot) return node.shadowRoot;
  if (node.tagName === "IFRAME" || node.tagName === "FRAME") {
    try {
      return node.contentDocument && node.contentDocument.body ? node.contentDocument : null;
    } catch (_) {}
  }
  return null;
}

// Parent across the edge of a shadow tree or frame.
function greppyAbove(node) {
  if (node.parentElement) return node.parentElement;
  var root = node.parentNode;
  if (root && root.nodeType === 11) return root.host || null;
  if (root && root.nodeType === 9) {
    try { return (root.defaultView && root.defaultView.frameElement) || null; } catch (_) {}
  }
  return null;
}

function greppyHolds(box, node) {
  for (; node; node = greppyAbove(node)) if (node === box) return true;
  return false;
}

// The elements that say a text themselves, not everything around them. Code is
// no text of the page. `pick` returns the elements that pass a test.
function greppySaying(pick, says) {
  var code = "script,style,noscript,template";
  function text(node) {
    var all = "";
    for (node = node.firstChild; node; node = node.nextSibling) {
      if (node.nodeType === 3) all += node.data;
      else if (node.nodeType === 1 && !node.matches(code)) all += text(node);
    }
    return all;
  }
  var nodes = pick(function (node) {
    return says(node.textContent) && !node.closest(code)
      && (!node.querySelector(code) || says(text(node)));
  });
  var around = new Set();
  nodes.forEach(function (node) {
    for (node = greppyAbove(node); node && !around.has(node); node = greppyAbove(node)) around.add(node);
  });
  return nodes.filter(function (node) { return !around.has(node); });
}

// Whether the node belongs to `document` or to a frame in it.
function greppyOnPage(document, node) {
  for (var doc = node.ownerDocument; doc; ) {
    if (doc === document) return true;
    var frame = null;
    try { frame = doc.defaultView && doc.defaultView.frameElement; } catch (_) {}
    doc = frame && frame.ownerDocument;
  }
  return false;
}

// Whether anything in `root` shows a tree of its own.
function greppyHasTrees(root) {
  return Array.prototype.some.call(root.querySelectorAll("*"), greppyInside)
    || (root.nodeType === 1 && !!greppyInside(root));
}

// Every match in the page, in page order. `root` is a document or element.
function greppyDeepAll(root, css) {
  var top = (root.nodeType === 1 && greppyInside(root)) || root;
  var everything = Array.prototype.slice.call(top.querySelectorAll("*"));
  if (top === root && !everything.some(greppyInside)) {
    return Array.prototype.slice.call(root.querySelectorAll(css));
  }
  var found = [];
  (function walk(all, depth) {
    for (var i = 0; i < all.length; i++) {
      if (all[i].matches(css)) found.push(all[i]);
      var inside = depth < 16 && greppyInside(all[i]);
      if (inside) walk(inside.querySelectorAll("*"), depth + 1);
    }
  })(everything, 0);
  return found;
}

// Rendered text of the element, with the trees inside it where they appear.
function greppyText(root) {
  var open = new Set();
  function mark(tree) {
    var all = tree.querySelectorAll("*");
    for (var i = 0; i < all.length; i++) {
      if (!greppyInside(all[i]) && !(tree.nodeType === 11 && all[i].tagName === "SLOT")) continue;
      for (var n = all[i]; n && !open.has(n); n = n.parentElement) open.add(n);
    }
  }
  mark(root);
  if (!open.size && !greppyInside(root)) return root.innerText || "";
  var out = "";
  function line() { if (out && out.slice(-1) !== "\n") out += "\n"; }
  function each(nodes, depth) { for (var i = 0; i < nodes.length; i++) walk(nodes[i], depth); }
  function walk(node, depth) {
    if (node.nodeType === 3) {
      out += String(node.nodeValue || "").replace(/\s+/g, " ");
      return;
    }
    if (node.nodeType !== 1 || depth > 200 || /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE)$/.test(node.tagName)) return;
    // For an element that is not shown, innerText is everything in it.
    var display = getComputedStyle(node).display;
    if (display === "none") return;
    var inside = greppyInside(node);
    if (!inside && !open.has(node)) {
      var text = node.innerText;
      if (!text) return;
      var block = !/^(inline|contents)/.test(display);
      if (block) line();
      out += text;
      if (block) line();
      return;
    }
    var own = !/^(inline|contents)/.test(display) || node.tagName === "IFRAME";
    if (own) line();
    if (inside && inside.nodeType === 9) {
      // Counting pixels and the like are frames as well.
      if (node.clientWidth > 1 && node.clientHeight > 1) out += greppyText(inside.body);
    } else if (inside) {
      mark(inside);
      each(inside.childNodes, depth + 1);
    } else {
      var given = node.tagName === "SLOT" && node.assignedNodes ? node.assignedNodes({ flatten: true }) : [];
      each(given.length ? given : node.childNodes, depth + 1);
    }
    if (own) line();
  }
  walk(root, 0);
  return out.replace(/[ \t]*\n[ \t]*/g, "\n").replace(/\n{3,}/g, "\n\n").trim();
}

// The topmost element at a point of `doc`, inside shadow trees too.
function greppyElementAt(doc, x, y) {
  var top = doc.elementFromPoint(x, y);
  for (var depth = 0; top && top.shadowRoot && depth < 16; depth++) {
    var inner = top.shadowRoot.elementFromPoint ? top.shadowRoot.elementFromPoint(x, y) : null;
    if (!inner || inner === top || inner.getRootNode() !== top.shadowRoot) break;
    top = inner;
  }
  return top;
}

// Where the viewport of the element's document lies in that of the page.
function greppyFrameOffset(el) {
  var at = { x: 0, y: 0 };
  for (var doc = el.ownerDocument; doc && doc !== document;) {
    var frame = null;
    try { frame = doc.defaultView && doc.defaultView.frameElement; } catch (_) {}
    if (!frame) break;
    var box = frame.getBoundingClientRect();
    at.x += box.left + frame.clientLeft;
    at.y += box.top + frame.clientTop;
    doc = frame.ownerDocument;
  }
  return at;
}
