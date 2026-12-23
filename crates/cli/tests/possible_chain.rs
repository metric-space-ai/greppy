//! `callees`, `path` and `impact` go on where the type of an object is unknown,
//! and say that the call is only possible. They ended there without a word.

use std::process::Command;

#[test]
fn a_chain_does_not_end_without_a_word_at_an_unknown_type() {
    let dir = tempfile::tempdir().unwrap();
    let (root, store) = (dir.path().join("repo"), dir.path().join("store"));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&store).unwrap();
    let init = Command::new("git").args(["init", "-q"]).arg(&root).status();
    assert!(init.unwrap().success());
    let source = "def rate():\n    return 1\n\n\nclass Cart:\n    def total(self):\n        return rate()\n\n\ndef checkout(cart):\n    return cart.total()\n\n\ndef page(cart):\n    return checkout(cart)\n\n\ndef alone():\n    return 2\n";
    std::fs::write(root.join("shop.py"), source).unwrap();
    let ask = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_greppy"))
            .args(args)
            .current_dir(&root)
            .env("GREPPY_STORE_DIR", &store)
            .env("GREPPY_TEST_SKIP_INFERENCE", "1")
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert_eq!(
        ask(&["callees", "checkout"]),
        "possible callee: shop.py:6 Cart::total — called in line 11, receiver type not proven\n"
    );
    assert_eq!(
        ask(&["path", "--from", "page", "--to", "rate"]),
        "no proven path from page to rate; a possible one, by calls whose receiver type is not proven:\n\
         shop.py:14  page\n  shop.py:15  checkout\n    shop.py:11  Cart::total  possible\n      shop.py:7  rate\n"
    );
    // What is proven stays as it was.
    assert_eq!(
        ask(&["path", "--from", "page", "--to", "checkout"]),
        "shop.py:14  page\n  shop.py:15  checkout\n"
    );
    assert_eq!(
        ask(&["path", "--from", "alone", "--to", "rate"]),
        "no path from alone to rate\n"
    );
    let reached = ask(&["impact", "rate"]);
    assert!(
        reached.contains("possible callers, receiver type not proven, of Cart::total — greppy who-calls Cart::total"),
        "{reached}"
    );
    let reached = ask(&["impact", "checkout", "--direction", "outgoing"]);
    assert!(
        reached.contains(
            "+ 1 possible callees whose receiver type is not proven — greppy callees checkout"
        ),
        "{reached}"
    );
}
