//! Two files define a function of the same name. Whoever imports one of them
//! calls that one, however the import is written.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

const API: &str =
    "export function load() {\n  return 1\n}\nexport default function main() {\n  return 1\n}\n";
const WORK: &str = "def work(a):\n    return a\n\n\nclass Cart:\n    pass\n";

const DEFINITIONS: &[(&str, &str)] = &[
    ("src/lib/api.ts", API),
    ("src/ui/api.ts", API),
    ("src/lib/user.service.ts", API),
    ("src/ui/user.service.ts", API),
    ("src/lib/index.ts", "export { load } from \"./api\"\n"),
    ("src/ui/index.ts", "export * from \"./api\"\n"),
    (
        "src/lib/via.ts",
        "import { load } from \"./api\"\nexport { load }\n",
    ),
    ("py/shop/__init__.py", "from .a import work\n"),
    ("py/shop/a.py", WORK),
    ("py/shop/b.py", WORK),
    ("py/shop/sub/__init__.py", "from .c import *\n"),
    ("py/shop/sub/c.py", WORK),
    ("py/other/__init__.py", ""),
    ("py/other/a.py", WORK),
];

/// Definition, and the function bodies that call it with their import before.
/// `t0`, `t1`, … are the callers in the order of this list.
const FORMS: &[(&str, &str, &str)] = &[
    ("src/lib/api.ts::load", "src/f/t0.ts", "import { load } from \"../lib/api\"\nexport function NAME() { load() }\n"),
    ("src/lib/api.ts::load", "src/f/t1.ts", "import { load } from \"../lib/api.js\"\nexport function NAME() { load() }\n"),
    ("src/lib/api.ts::load", "src/f/t2.ts", "import { load } from \"../lib\"\nexport function NAME() { load() }\n"),
    ("src/lib/api.ts::load", "src/f/t3.ts", "import { load } from \"../lib/via\"\nexport function NAME() { load() }\n"),
    ("src/lib/api.ts::load", "src/f/t4.ts", "import { load } from \"@/lib/api\"\nexport function NAME() { load() }\n"),
    ("src/lib/api.ts::load", "src/f/t5.ts", "import { load as l } from \"../lib/api\"\nexport function NAME() { l() }\n"),
    ("src/lib/api.ts::load", "src/f/t6.ts", "import * as api from \"../lib/api\"\nexport function NAME() { api.load() }\n"),
    ("src/lib/api.ts::load", "src/f/t7.ts", "import * as lib from \"../lib\"\nexport function NAME() { lib.load() }\n"),
    ("src/lib/api.ts::load", "src/f/t8.ts", "export async function NAME() {\n  const { load } = await import(\"../lib/api\")\n  load()\n}\n"),
    ("src/lib/api.ts::load", "src/f/t9.js", "const { load } = require(\"../lib/api\")\nfunction NAME() { load() }\n"),
    ("src/lib/api.ts::load", "src/f/t10.js", "const api = require(\"../lib/api\")\nfunction NAME() { api.load() }\n"),
    ("src/lib/api.ts::main", "src/f/t11.ts", "import main from \"../lib/api\"\nexport function NAME() { main() }\n"),
    ("src/lib/user.service.ts::load", "src/f/t12.ts", "import { load } from \"../lib/user.service\"\nexport function NAME() { load() }\n"),
    ("src/ui/api.ts::load", "src/f/t13.ts", "import { load } from \"../ui\"\nexport function NAME() { load() }\n"),
    ("py/shop/a.py::work", "py/shop/t14.py", "from shop.a import work\n\n\ndef NAME():\n    work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t15.py", "from .a import work\n\n\ndef NAME():\n    work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t16.py", "from shop import a\n\n\ndef NAME():\n    a.work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t17.py", "from . import a\n\n\ndef NAME():\n    a.work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t18.py", "import shop.a\n\n\ndef NAME():\n    shop.a.work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t19.py", "import shop.a as x\n\n\ndef NAME():\n    x.work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t20.py", "from shop.a import work as w\n\n\ndef NAME():\n    w(1)\n"),
    ("py/shop/a.py::work", "py/shop/t21.py", "from shop import work\n\n\ndef NAME():\n    work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t22.py", "def NAME():\n    from shop.a import work\n    work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t23.py", "from shop.a import (\n    Cart,\n    work,\n)\n\n\ndef NAME():\n    work(1)\n"),
    ("py/shop/a.py::work", "py/shop/t24.py", "from .a import *\n\n\ndef NAME():\n    work(1)\n"),
    ("py/shop/a.py::work", "py/shop/sub/t25.py", "from ..a import work\n\n\ndef NAME():\n    work(1)\n"),
    ("py/shop/sub/c.py::work", "py/shop/t26.py", "from shop.sub import work\n\n\ndef NAME():\n    work(1)\n"),
    ("", "py/shop/t27.py", "from requests import work\n\n\ndef NAME():\n    work(1)\n"),
];

fn write(root: &Path, file: &str, source: &str) {
    let path = root.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, source).unwrap();
}

fn callers(root: &Path, store: &Path, target: &str) -> BTreeSet<usize> {
    let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
        .args(["who-calls", target])
        .current_dir(root)
        .env("GREPPY_STORE_DIR", store)
        .env("GREPPY_TEST_SKIP_INFERENCE", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let has = |name: String| {
        text.split(|c: char| !c.is_alphanumeric())
            .any(|word| word == name)
    };
    (0..FORMS.len()).filter(|i| has(format!("t{i}"))).collect()
}

fn targets() -> BTreeSet<&'static str> {
    let defined = DEFINITIONS.iter().filter(|(_, source)| *source == WORK);
    let named = FORMS.iter().map(|(target, ..)| *target);
    named
        .filter(|target| !target.is_empty())
        .chain(["src/ui/user.service.ts::load", "src/ui/api.ts::main"])
        .chain(defined.map(|(file, _)| match *file {
            "py/shop/b.py" => "py/shop/b.py::work",
            "py/other/a.py" => "py/other/a.py::work",
            _ => "py/shop/a.py::work",
        }))
        .collect()
}

#[test]
fn every_spelling_of_an_import_finds_the_function_it_names() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("p"), dir.path().join("s"));
    std::fs::create_dir_all(root.join(".git")).unwrap();
    for (file, source) in DEFINITIONS {
        write(&root, file, source);
    }
    for (i, (_, file, source)) in FORMS.iter().enumerate() {
        write(&root, file, &source.replace("NAME", &format!("t{i}")));
    }
    for target in targets() {
        let expected = FORMS
            .iter()
            .enumerate()
            .filter(|(_, form)| form.0 == target)
            .map(|(i, _)| i)
            .collect::<BTreeSet<_>>();
        assert_eq!(callers(&root, &store, target), expected, "{target}");
    }

    // What a file only hands on is as much a part of it as a definition: the
    // files that import through it did not change.
    write(&root, "src/lib/index.ts", "export * from \"../ui/api\"\n");
    write(&root, "py/shop/__init__.py", "from .b import work\n");
    let fresh = dir.path().join("fresh");
    for target in targets() {
        assert_eq!(
            callers(&root, &store, target),
            callers(&root, &fresh, target),
            "{target} after the change"
        );
    }
    assert_eq!(
        callers(&root, &store, "src/ui/api.ts::load"),
        BTreeSet::from([2, 7, 13])
    );
    assert_eq!(
        callers(&root, &store, "py/shop/b.py::work"),
        BTreeSet::from([21])
    );
}
