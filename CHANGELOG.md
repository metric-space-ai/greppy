# Changelog

All notable changes are documented here. Greppy follows Semantic Versioning.

## [0.4.18] — 2027-01-02

### Changed

- `web console` keeps the newest 4 MB of a page's messages and the first 16 KB of a
  long one, and says how many older ones made way. Everything was kept before; a
  page that logs megabytes grew by 6 MB a second, and its console could not be
  read at all.

### Fixed

- A page that makes functions from long texts no longer grows for as long as it is
  open. The check for bots that many sites use does this every second: its
  page took 12 MB more each second, in the background as well, and brought a run
  on a small server close to 1 GB.
- On a machine with less than 4 GB a page is freed when it is left. The browser was
  meant to do so, but its page process never learned how much memory there is and
  kept two old pages whole, a map among them. `--max-ram` now reaches it, too.
- A page that was left is freed even if it has a frame in it, if one of its workers
  still reports, or if a request, a socket, a font or a stream of it never comes to
  an end. Such a page stayed for as long as its site was open; each visit to a map
  kept 90 MB.
- A shared worker ends with the last page that uses it. It ran on for good.
- A page can be left while one of its workers waits for a server that never answers.
  The browser waited with it.
- Workers, scripts and requests whose address a page makes from its own data
  (`blob:`) work. The browser took them for addresses outside the web and refused
  them, so editors, maps and viewers that start their workers this way stood still.
- These addresses end with the page or worker that made them, and only pages of the
  same origin can load them, pictures included. They outlived their page before. A
  page that is kept for going back keeps them until it is freed. The address of a
  part of some data (`slice`) works.
- A page that kept only a part of some data, as when it sends a file piece by piece,
  lost all its scripts once the whole was collected. A piece of a chosen file is that
  piece, however it is read; some ways gave the whole file.
- The requests of a page end with it, also when the server never answers. They took a place
  among the connections for as long as the browser ran. Those meant to outlive the page
  (`keepalive`) still do.
- Going back or forward never sends a form again. On a small server, where a page is not
  kept, `web back` to a page that a form had led to sent the form a second time, or sent
  it to the address the site had led on to: `Error 405` instead of the map.
- A worker that a page ends is gone at once. One that waited for work stayed with all it
  held until the page was left.
- A file that two parts of a page, or two pages, ask for at once is no longer empty for the
  second when the first gives up, and the second no longer waits for ever when the
  first is a worker that stands still for it. Nor is a file empty that the server
  confirms as unchanged while it is still arriving.
- A page that asks one server for more than about sixty files at once gets them all.
  Each request opened a connection of its own, those beyond the limit failed as
  `CORS check failed`, and about one visit in ten to a GitHub project stayed half
  built. Over HTTP/2 the first connection now serves all of them.
- A page that still computes after it has loaded is waited for, up to a second. On one
  core `web open` showed some pages before their scripts had filled in what they fetched.
- A page with many canvases no longer starts a thread pool for each of them. On a
  machine with five cores a map ran 370 threads, and 2,500 with its workers.
- `web back` and `web forward` to a page that has to load again wait for it. They
  reported the page that was still shown.
- `web back` from a page that came after a question of its own about cookies, as with
  Google Maps, leads to the page before the question.
- A run in a folder without any code no longer unpacks and loads the model for the
  search by meaning. It took 320 MB and two seconds of CPU at the start.
- `search --path` after a change that touched no code no longer takes an index
  without meanings for a complete one.
- `greppy update` tries again while the new file is still held by a process that was
  just starting. It gave up with `Text file busy`.
- An answer of the browser that is too large says so instead of closing the
  connection, and scripts get the console messages after `clearPageErrors()`.

## [0.4.17] — 2027-01-01

### Changed

- `web scroll` without a target goes one screen down instead of failing.
- Reading a PDF or an office file takes at most half of the memory that is free, in
  the machine and in the limits of a service around it, and never more than the
  1 GB it could take before. On a small server one such file could bring down the
  service with the whole run in it.

### Fixed

- The built-in Git takes commits into a repository whose `.git/objects/pack` is
  missing, as in copies that leave out empty folders. `fetch` wrote what it
  received to the root of the file system: as root it then reported success
  although nothing had arrived, and a finished `greppy -p --deliver` run could not
  hand in its work. `fetch` now makes the folder, like Git, and fails when an object
  it was asked for is not there afterwards.
- `fetch` of a name the other repository does not have is an error instead of a
  silent success.
- `git stash pop` and `apply` no longer say "No stash entries found" when the stash
  only conflicts with newer changes; the entry was always kept. `stash save TEXT`
  keeps the text, and `stash -q` is quiet.
- `rename` and a change of parameters look for what is left where the source is.
  They passed over a module in a folder named `target`, and a file that a build had
  written and Git ignores could refuse the edit.

## [0.4.16] — 2027-01-01

### Changed

- The browser takes less memory. Its shared drawing surfaces were 16 MB each
  however small the page, and on systems that hand out memory in pages of 2 MB
  unasked, as AlmaLinux and its relatives do, 30 MB more were held and never
  used. Two recorded series of searches and pages peaked at 534 MB instead
  of 622 MB and at 576 MB instead of 696 MB (medians of six runs each), with the
  same answers and no more computing.
- A page with a large form is shown sooner. All labels were gone through again for
  every field: 0.78 seconds for 200 fields and 1000 labels, now 0.06.

### Security

- One D-Bus message could end the connection of `greppy desktop` to the desktop on
  Linux, or make it use up the memory (RUSTSEC-2026-0740, RUSTSEC-2026-0741). The
  corrected releases are used now.

### Fixed

- `greppy search` and `search-symbol` in a folder without code answer at once and
  say so. They unpacked the language model first, which took 3 seconds and
  272 MB, and then reported an index that is not available. A research agent that
  tried `search` in its empty folder needed twice the memory of one that did not.
- A page under an empty dialog is shown. Many consent banners keep their content in
  a frame of another site; of such a page, for example heise.de, only the dialog
  without any text was shown.
- `greppy web do "click … --tab A" :: "observe --tab B"` shows both tabs. When both
  were open at the same address with the same text, the answer to the click was
  left out. `web observe --json` names the session and the tab it looked at.

## [0.4.15] — 2026-12-27

### Added

- `"ends_when_complete": true` in a `--deliver` contract ends the run with the
  write that completes its files. In 34 of 34 measured researches the agent
  then only checked the file once more and said that it was done, which was a
  third of all tokens it read.
- `greppy web read` and `web open` show the text and tables of Word, Excel and
  PowerPoint files, as they do for PDF files.
- `greppy write` on a `.json` file says that it is valid JSON and what its lists
  hold.
- A page whose scripts were refused their content says so and names the server,
  for example `api.example.com (403)`. Such pages looked merely empty.

### Security

- One D-Bus message with a header field or a flag that `greppy desktop` did not
  know cut it off from the desktop on Linux (RUSTSEC-2026-0724). Such fields and
  flags are ignored now.

### Fixed

- PDF and office files are read in a process of their own with a limit on time
  and memory. A small file could fill the memory, or end the browser together
  with the pages that were open. What is too large to read is left out, and
  says so; one damaged page no longer hides the pages of a PDF after it.
- "Reject non-essential cookies" and its like are recognised as a refusal, and
  so is saving a selection in which nothing optional is chosen. The window
  stayed over the page before.
- A header that is made `position: fixed` or floats only after the page was laid
  out, as many do once it is scrolled, is shown again. It had vanished, and asking
  for a place in it ended the page's scripts: the page then took 15 to 25 seconds.
- A frame that may run no scripts no longer ends the scripts of the page it is in.
- Should a page's script thread be lost after all, the page is opened again at once
  instead of after 15 seconds.
- A cookie question whose button was not ready for the first click is clicked
  once more instead of staying over the page.
- A page that shows nothing yet because its scripts still build it is waited for
  up to five seconds instead of being handed over empty.
- `performance.timing` and `performance.timeOrigin` hold times of the day. They
  counted from the start of the page and of the machine, and the measuring script
  "boomerang" of many sites then counted up from minus the current time: the page
  kept a processor busy until the browser ended, which made every page read after
  it take twice as long.
- A script that computes for more than 30 seconds without a break is ended; the
  page and the session stay usable.
- `greppy web read` on a PDF or another file no longer prints only "Unknown
  content type" when it is the first page of a session. The document stood
  before the last bytes of the file were there; now they are waited for.
- Pages that blend with `screen` or `exclusion` no longer end the browser engine.
- Scripts of type `module` from another host run. They were fetched ahead
  without the `Origin` header, and the stored answer then failed the CORS check;
  the store also returned answers for requests that differ in a header its
  `Vary` names.
- A page that already has its text is shown after twelve seconds, even if its
  scripts still work and files still arrive. `greppy web open` used to end with
  an error after thirty, and `web read` took as long.
- The answer to a `HEAD` request over HTTP/2 is no longer taken for a broken
  gzip file, which left pages without what their scripts asked for.
- The network budget is one for each page again. It counted what the whole
  session had read, so that after some fifteen pages every further one was
  called incomplete, and pages reached by a click could lose their scripts.
- What a frame of a page loads by itself no longer counts as the page's own
  answer, which gave a wrong status or let the page run into the time limit.
- `greppy web read` without an address never replaces the browser process first.
  With much memory in use it did, and then found no page to read.
- When the browser process is replaced for its memory, the other open tabs, also
  those of other sessions, are put aside and come back when they are asked for.
  They were lost.
- A tab that comes back is loaded under the network rules of its session, and
  `web tab select` shows the page at once.
- An answer of the model that has arrived whole is used, however the connection
  ends. It was thrown away and asked for again.
- The status of a page is that of its document. After a refused question about
  cookies it could be that of a script which asked for the same address.
- A click on "ablehnen" takes no button on which that is only a part, such as
  "ablehnen und bezahlen", and a hidden button no longer delays it by seconds.
- A folder counts as handed in only with a file that the commit holds. One that
  was emptied, or holds only what Git leaves out, passed.
- A run that the model breaks off reports the turns and tokens it has used. It
  reported none.
- After the check command of `--deliver` the files are looked at once more. The
  command could spoil them, and the result was still "done".
- How much of a long PDF is read depends on the work it takes and no longer on
  what else the machine does. A busy one could show 388 of 449 pages.
- A look at a page that has little time does not wait for a file to be read for
  longer than that.
- Of a file that has to be asked for again each time, the browser keeps the last
  answer. It kept all of them.
- A click on a page that is still being built is repeated for up to four seconds.
  Its eight tries could be over in a tenth of a second.

### Changed

- Scripts that ask for sizes and places while they build a page get their answer
  from the layout alone. The tree of painting layers was rebuilt for every such
  question and took half of the time of such pages.
- `nomodule` scripts, scripts of other types and pictures with `srcset` are not
  fetched ahead any more.
- Styles that scripts ask for of elements that are not displayed are resolved
  once and not for each property, and what a request for a font needs is put
  together only for such a request. The two were up to a quarter of the
  processor time of a page.
- Large scripts that the next page of the same site uses as well are parsed
  once.
- `search-code` and `search-pattern` search with greppy's own engine and need no
  `grep` on the machine; only back references such as `\1` still do. Free disk
  space and parent processes are read without `df` and `ps`.
- The browser that an earlier version of greppy unpacked is removed a day after
  its last use. Each update left 180 MB behind for two weeks.
- When the last file of a `--deliver` contract is written, its answer also says
  that every file to hand in is there.
- In `greppy web do "click @1" :: observe` the page is shown once and not twice.
  In measured researches this was 8 % of all new input. What was there only right
  after the step is still named. Steps are reported in a line each.
- A long PDF is read without listing all of its pages again for every page.
- The pages of a file are put into the browser at once. They were laid out and
  drawn anew after each one, which took most of the time of a long catalogue.
- A page lists only those links that its controls do not show already, and not
  all of them again because of one.

## [0.4.14] — 2026-12-26

### Index

- A folder named `build`, `target`, `coverage` or `obj` is indexed where Git
  tracks source in it. Whole modules were missing, and `who-calls` left out the
  calls in them without a word.

### Web

- A page that keeps changing, as one with a clock does, no longer grows while
  nobody looks at it: every picture of it was kept, half a gigabyte after a
  minute.
- `web open` and `web goto` refuse a cookie question that covers the page and
  answer with the page. That took a call of its own on nearly every site. The
  answer says so with `cookies: "refused: …"`; `--cookies keep` leaves the
  question as it is. Only a button that refuses is used, never one that agrees.
- A click that answers a dialog waits until the dialog has faded out, instead of
  showing it once more.
- `web click text=senden` finds the button "Jetzt senden" if nothing says just
  "senden", if it is the only one; it gave up after six seconds. `web find`,
  `web extract`, `web inspect` and `web dom html` answer with such elements at
  once and say so.
- `web expand`, `web next`, `web tabs`, `web close` and `web stop` work, and
  `greppy expand` takes the cursor of a web answer.
- `web` commands are understood by the names other browser tools have for them
  (`eval`, `text`, `links`, `snapshot`, `navigate`, `key`, `sleep`, …), as one
  quoted word (`web "open URL"`) and with several addresses (`web read URL URL`).
- Large pages open with a third to half of the work on a small machine. A page
  that is still loading was laid out and drawn anew for every change, though
  nobody sees it then.
- A page fetches only the fonts that its text needs. All of them were fetched,
  one for every script and weight: two of three requests on some pages. Icons
  for a browser tab and pages that may be opened next are not fetched at all.
- `document.fonts.load()`, `check()` and `status` exist; a script that used them
  ended there.
- A page that removes a cookie for its host no longer loses the one of the same
  name for its domain. Sites asked for consent again on every page.
- A cookie question on a page of its own, as Google has one, is refused too, and
  the answer shows the page behind it.
- A parsed page that lacks only the answer of a silent tracker is shown after two
  quiet seconds instead of eight.
- `web dom html`, `web inspect` and `web observe` print the page without the marks
  that greppy puts on every button and link.
- The browser leaves when it is not used, also if nobody ever opened a page in it
  or a request broke off. It stayed until the machine was restarted.
- A browser process that is started without its channel says so. It took a file
  of its own for the channel and crashed.

### Agent

- When the agent writes a file that `--deliver` checks, the answer says whether
  the file is valid and matches its schema, and what is in it. Agents looked
  through it once more with a script of their own.

## [0.4.13] — 2026-12-25

### Index

- Rust aliases that stand for each other, `type A = B; type B = A;`, ended the
  whole index with a stack overflow.

### Navigation

- `who-calls` finds the calls on a value that was taken out of a container into a
  variable in Rust: `let s = items.first().unwrap()`, `let s = found?`,
  `lock.lock().unwrap()` and `cell.borrow()`. It said `no callers`, as it did
  for `await` on a `System.Threading.Tasks.Task<Box>` in C#, for `box->open()`
  on a `std::optional` and for a Python parameter of the type `Union[Box, None]`.
- Types that only a comment tells count, too: `@param`, `@var` and `@return` in
  PHP, `@param`, `@type` and `@returns` in JavaScript. Those calls were
  `possible`.
- So do types without a name: `tests := []struct{ in *Box }{ .. }` in Go and
  `({ box }: { box: Box })` in TypeScript. What is read of them is no longer a
  `possible use` of all fields with that name.
- And these: a type in a string (`"list[Box] | None"`), `Rows = list[Box]`,
  `cast(Box, x)`, `*boxes: Box`, `**boxes: Box`, `type[Box]`,
  `Callable[[], Box]`, `(x := boxes[0])` and `x, *rest = boxes` in Python;
  `TryGetValue(key, out var box)` and `from box in boxes` in C#; `make([]Box, 3)`
  and `...Box` in Go; `by lazy` in Kotlin; `boxes(0)`, `found.get` and
  `case Some(box)` in Scala; `as! Box` and `case let box as Box` in Swift;
  `(x as Box)` in Dart; `Box{}`, `optional.value()` and `(*box)` in C++; `tap`
  and `for` in Ruby; `Pick<Shop, "boxes">`, `[first, ...rest]` and
  `boxes.map(({ size }) => size)` in TypeScript.
- The parts of a tuple are known, also those that another file gives:
  `for name, box in pairs()`, `pair[1]` and `(k, (n, box))` in Python,
  `[string, Box]` in TypeScript, `(int n, Box box)` and `Tuple` in C#, `Pair` in
  Kotlin, `std::pair` and `std::get<1>(pair)` in C++, records in Dart, tuples in
  Swift and Scala, and `array{n: int, box: Box}` in the comments of PHP.
- So is what a function without types gets where a type tells it:
  `run(box => box.open())` with `run(cb: (box: Box) => void)`, `Action<Box>` in
  C#, `Consumer<Box>` and interfaces of one method in Java, and the like in
  Kotlin, Swift, Scala and Dart. `boxes.each(&:open)` in Ruby counts, too.
- In Rust, too: `shop.run(|box| box.open())` with `F: Fn(&Box)`, a field
  `on: Box<dyn Fn(&Box)>`, what `make()(1)` gives, and `type Rows = Vec<(u8, Box)>`
  of any file.
- What a pattern leaves out counts: `|_, _, box|` in Rust took the type of the
  second place, and `const [, box] = pair` in TypeScript had none.
- Scala's functions with several parameters are read, `(name, box) => ...` and
  `boxes.foldLeft(0)((sum, box) => ...)`, and from the right the element comes first.
- `for i, (name, box) in enumerate(pairs)` in Python took `name` for the box.
- `box..open()` in Dart is a call and no use.
- `impact` and `trace` name the definitions if a name stands for several, as
  `who-calls` and `brief` do. `impact` answered for all of them at once and
  `trace` for the first, and neither said so.
- `brief` answers in a fraction of a second. In a large Rust repository it took
  2 to 10 seconds, as it sketched the whole call tree below the function for the
  offer to expand it, and looked up `String` once for every `new`. The tree is
  now sketched when it is expanded, from the source as it then is.
- `isolate` says why there is no answer for a name that is unknown or stands for
  several definitions. It listed `direct callers and usages: 0` first.
- `options.setdefault()` with `**options` in Python calls no `setdefault` of the
  project.
- In Rust, `who-calls` finds the calls in `assert_eq!(..)`, `println!(..)` and
  `format!(..)` of files that say `use crate::*;` in a crate with a `lib.rs` and
  a `main.rs`, or `use rayon::prelude::*;`. There it had none of them.
- Functions and types within a macro are known: `cfg_rt! { pub fn spawn() .. }`,
  `pin_project! { .. }`, `cfg_if! { .. }` and `lazy_static! { .. }`.
- Paths of Rust lead to what they name: into `mod hash { .. }` of a file, to what
  a module only hands on with `pub use`, to the file of `#[path = ".."] mod a;`,
  and with `use a::{self, ..}` into the crate `a`. `other::open()` is no longer
  taken for the method `open` of a type in `other`.
- A type counts where a path begins with it, `Handle::new()` and
  `Vec::<Handle>::new()`, and a method where it is handed on, `map(Handle::of)`.
- Rust types that are written with a path have the methods of that very type:
  `table.len()` with `table: &dense::Table` was taken for the `Table` of the same
  file, and `value.as_array()` with `value: &serde_json::Value` for that of a
  `Value` in the project.
- `if is_open(door)` behind the pattern of a `match` arm and `Poll::Ready` in it
  bind no names. Calls of `is_open` or `Ready` in the arm were lost.

### Search

- `search-pattern` reads only files that can have a match, and is 30 to 100 times
  as fast in large repositories. It names the function around a match, and no
  longer the `static` within it.

### Rename

- `rename` is 2 to 20 times as fast.
- Rust functions, methods and types are renamed where it refused before: if the
  name is also one of the standard library or of another crate, a variant of an
  enum, a type parameter or a method that is called on a value, if
  `Handle::new()` occurs, and if an import of several lines has the name.

## [0.4.12] — 2026-12-24

### Speed

- Queries take up to half less time: `who-calls` in HarfBuzz 24 instead of 55 ms.
  Each one read all edges of the project to look for a Rust library, also in a
  project without Rust.
- The index has four indexes less that others cover or that nothing asked for.
  Django's takes 19 MB less than with them, and writing it is faster. An index
  of an earlier version loses them the next time that it is updated.

### Navigation

- A getter, property or field that is read without `()` has its uses:
  `who-calls A.size` said `no callers` for `a.size` in JavaScript, TypeScript,
  Kotlin, Swift, Scala, Dart and C. Greppy goes by the type of the value, so of
  two classes with a `size` only the one meant is found, and in C++, Java,
  Python and C# reads no longer lead to another class with that field. Zstandard
  has 2,300 more uses, HarfBuzz 5,300, Django 2,500.
- `x.query`, where nothing says what `x` is, is a `possible use` of the only
  `query` there is. It counted as a use of it, as did `query` alone, in an import
  or in a type: `from django.utils import timezone` used the `timezone` of a
  database class, and `errors.Issue` in zod the `errors` of a class 130 times.
- `this.size = size` and `self.size` are uses of the field `size`, and so is
  `box..size = 3` in Dart.
- `import Shape from "./box"` and `const Shape = require("./box")` mean the
  `class Box` that the file exports, with its methods and in `extends Shape`.
  `who-calls Box.open` said `no callers`.
- `export { load as fetch } from "./api"` is a use of `load`.
- `filepath.Match()` in Go is no call of a method `Match` of the project, and
  `checks.slug()` in JavaScript none of a `slug` that `./checks` does not have.
  The name of an imported module is no use of a variable of that name: in zod
  600 uses of `z` and `schemas` were wrong.
- `useStore()` is a call of `const useStore = create()`, in the file, where it
  is imported and, in Go, C, Kotlin and Swift, in the files that see it.
  `who-calls` listed the import only; in Django 670 calls of `gettext_lazy`,
  `path` and others were missing.
- `const { load } = require("./api")` is one more name of `load`, not a second
  definition that makes `who-calls load` ask which one is meant.
- What `const make: () => Box` gives is a `Box`.
- `[Box]` counts as a use in a file that has `<Box/>`, too.
- `interface Box` and `const Box` of one TypeScript file are one answer.
  `who-calls` asked which one is meant, and `new Box()` was not listed.
- `import p.Outer.Inner;` is a use of `Outer`, too, in Java, Kotlin, Scala and
  C#, and `import static p.Kind.ONE;` one of `ONE`.
- `Box.a` is the member `a` of `Box` and not the file `a.py`.
- An attribute that only an assignment defines is a symbol: `self.size = 1` in
  Python, `this.size = 1` in JavaScript, `@size = 1` in Ruby. `who-calls
  Box.size` said `no symbol`; in Django 10,000 more uses are known, among them
  those of `HttpRequest.META`. The index grows by 2 %.
- Fields are symbols in Go, TypeScript, PHP, Dart and Python, and in the constructors of
  Kotlin, Scala and TypeScript, as are `attr_reader` in Ruby, `b` of `int a, b;`
  and fields that hold a function in C. `who-calls` said `no symbol`.
- A Java or PHP method that has the name of a field of its class is in the
  index. It was missing: Gson's `GsonBuilder.serializeNulls()` had no callers.
- `@Mark` in Java and Groovy, `[Mark]` for `MarkAttribute` in C# and `@mark` for
  a constant in Dart use what they name. `@interface` and nested classes in
  Groovy are symbols.
- `Shapes::Box.new` in Ruby is a `Box`.
- An imported Java type is meant although a class of the file has an inner class
  of that name.
- Calls through several modules, `models.base.build()` in Python and
  `a.base.build()` in JavaScript, have a target. They were missing.
- Of several classes with one name the one of the module is meant:
  `smtp.EmailBackend()`, `new z.ZodError()`, and `super().clean()` in a
  `class Low(forms.Field)`, which led to another `Field` in Django 38 times.
- Which class a subclass extends is known by its file and not only by its name.
  Methods of `class Q(tree.Node)` are no longer possible targets of calls on
  another `Node`, and all subclasses of a class are found, not one of each name.
- `Config{Name: "x"}` in Go uses the field `Name`.
- `text` in `app.text.Box`, `os.path.sep` or `package text` is no use of a
  method `text`. The names of modules made up one of ten references in Django.
- `System.err` and `string.Empty` are no uses of what a project calls so.
- `who-calls text` no longer asks which one is meant if there is a `Text`.
- What a function defines in its body is not used by other files because they
  use the same name: a `type Shape` in a test counted as the `Shape` of the
  whole project. In Bash, Lua, PHP and Ruby it is there for all, and so is what
  a function hands on, as in `wrapper.clear = clear`.
- `who-calls` lists every place in which a caller uses the symbol. In a function
  that also calls it, the other uses were missing.
- `new Box(1)`, `Box box(1);`, `Box box{1};` and `Box box;` in C++ call the
  constructor of `Box`. It had callers only for `Box(1)`.
- A `.h` file that names something of `std::` is read as C++.
- `import datetime` and `import { path } from "node:path"` are no uses of a
  `datetime.py` or a function `path` that the project happens to have. In Django
  250 calls of `datetime.date()` and others led to its template filters.
- The components of Java and C# records are symbols: `who-calls Row.cell`,
  `rename Row.cell size`.
- The members of `type Shape = { side: number }` have their uses in the file that
  defines the type, such as the `Props` of a component. Those of
  `Shape & { rad: number }`, `Shape | null` and `Readonly<Shape>` are known.
- `{ size: 1 }` is a use of `Box.size` where the TypeScript code says that it is
  a `Box`: `const b: Box = …`, `… as Box`, a parameter or a returned value.
- In a Python function that has a `list[Box]` among its parameters, a `b: Box` is
  a `Box` again, and so is the `x` of `x.area() for x in boxes`. Calls on both
  were "possible callers", or went to a function of that name.
- What a Swift protocol or a pure virtual C++ method declares is a symbol.
  `rename Shape.area` found the one of a subtype and changed only that. A
  property of a Swift protocol or a Kotlin interface goes with those that
  fulfil it.
- `struct Mug { let rim: Int; func top() .. }` on one line has a `Mug.rim`.
- In Swift the `q` of `s.size + q.size` and of `!q.ok` has its type.
- Rust: `t.paint()` and `T::paint(&t)` with `T: Draw`, `Draw::paint(&t)`,
  `<Dot as Draw>::paint(&t)`, what a trait has of another one, and receivers like
  `Dot { hue: 1 }` and `Can` in macros are calls of the method they mean.
- `z.Card` in TypeScript is the type of the module `z`, also where another module
  has a type `Card`, and also where `z` reaches the file through
  `export * from "./index"`. These uses were missing, or went to the other type.
- `who-calls` lists the uses outside of every function of a file that also calls
  the definition there: `let a: Card;` beside `new Card()`.
- A test tells the type of a value where it holds: `isinstance(x, Box)`,
  `x instanceof Box`, `x is Box`, `x.is_a?(Box)`, `case Box:` of a `switch` on the
  type in Go, and the variables that a pattern in Java, C# and C++ names. Under
  it, right of an `and`, and below `if not .. return`, `x.area()` is a call of
  `Box.area`.
- `who-calls` lists possible callers outside of every function, too. It said
  `no callers` where a script or a test file calls a method of a value whose type
  is not known.
- `impact` names the files that use the symbol outside of every function, with the
  line: `a.test.js:4  <module>  test`. It said `nothing reached` for what only a
  test in JavaScript calls, as `test("adds", () => { add() })` is in no function.
  `brief` counts these tests, too, and names such files.
- `impact Mem.get` goes on from `store.get()` with `store: Store`, a base class or
  interface of `Mem`, as it did in Rust. It said that nothing depends on it.
- `cls()`, `type(self)()`, `new this()` and `self.class.new` give one more of the own
  class, so that `Job.of().run()` is a call of `Job.run`.
- A Go struct with an interface in it, `type Server struct { Store }`, hands calls
  on to the types that fulfil it.
- `<Card/>` is a call of `Card` for `callees`, `path`, `trace` and `brief`, which
  did not know it.
- `Card.vue` and `Card.svelte` are the component `Card`: `who-calls Card` lists every
  `<Card/>`, also as `<shop-card/>` in Vue and where nothing imports it, and what
  JavaScript does with it. It said `is a module, not a function`. `impact` goes from
  a function through the components that need it to the pages, `{{ total() }}` in
  the markup is a call, and `rename Card` says that it is a file to be moved.
- `() => import("./Card.vue")` and `lazy(() => import("./card"))` are uses of what
  the file exports by default.
- `latest_run.py` is no test, and `src/__tests__/a.js`, `spec/a.rb` and
  `ShopTest.java` are.
- `who-calls` on a field says how many lines read a field of that name of a value
  whose type is not known, and lists them if they are few.
- `shop::Box` in C++ is the class where a source file has its constructor, too:
  `namespace shop { Box::Box() {} }`. These uses were missing.
- `self.inner.flush()` in a method `flush` hands on to another object. If no other
  definition had the name, `who-calls` and `impact` took it for a call of itself.
  It is now listed as a possible use.
- `load` in `const api = { load() { return load(); } }` is a member of the object
  in JavaScript and TypeScript. Greppy took it for the function that `load()`
  calls, so that `who-calls` had no callers of the `load` that the file imports,
  and `rename` changed the import but not the calls. `api.load()` is now known to
  mean the member, in other files, too.
- A parameter that `mock.patch` or `parametrize` fills in is no use of a fixture
  or function of that name.
- What stands in a list, a map, a promise or a channel has its type:
  `shop.items[0].area()`, `for box in shop.all()`, `boxes.map(b => b.area())`,
  `(await load())[0]`, `by.get("a")?.area()`. That holds for fields and functions
  of other files, for named containers like `type Rows = Box[]`, and for types of
  the project with a parameter: `repo.find().area()` with `Repo<Box>` or
  `class BoxRepo extends Repo<Box>`, in TypeScript, Java, C#, Kotlin, Python, Go
  and C++. These calls were "possible callers", or went missing. Calls and uses
  known for certain grow by 2,600 in HarfBuzz and 1,800 in zod.
- C and C++ functions that return a reference, `Box &make()`, operators, and
  `int (run)(int a)` are symbols. They were not in the index: HarfBuzz has 330
  more.
- `a + b`, `box[0]`, `*box` and `box->area()` in C++ go by the operators that the
  type has.
- `user.is_active`, where nothing says what `user` is, is no longer a certain use
  of the only method of that name if a class has a field `is_active`. All of them
  are listed as possible.
- `seen: { box: Box }` in a TypeScript class does not give the class a `box`.
- `text.trim()` calls the `trim` of a class of the project if `text` is one.
- `box?.area()` in Kotlin is one call, not a call and a use.
- `typedef struct box_s { .. } box_t;` in C: `b->size` with `box_t *b` is a use of
  `box_s.size`. Zstandard has 4,700 more certain uses.
- `self.size` in a base class, whose subclasses each have a `size`, possibly reads
  these. A stand-in in the tests with the same attribute no longer counts beside
  the class that is meant.
- A class with the name `Field` has fields: `who-calls Field.name` left out the
  uses in the class and those below it.

### Rename

- A parameter or a variable of a function that is called as the renamed field,
  function or class stays as it is, in all languages: `this.total = total`
  becomes `this.sum = total`. Greppy renamed it, too, and all others of that name
  in the file. `{ total }` becomes `{ sum: total }`, and `fr(total: 2)` stays if
  `total` is a parameter of `fr`.
- Rust: `host.greet()` with `impl Greets for Host {}` is a call of the method that
  the trait `Greets` does itself, and `crate::greet::Host` no longer keeps `rename`
  from changing a function `greet`.
- `class Node { Node left; }` uses itself. `who-calls Node` left these uses out,
  and where the project had a second `Node`, `rename` left them as they were.
- `rename` in C and C++ works where another file has the name, too, such as two
  `static` functions `run`. It ended with `failed its postcondition`. It takes the
  prototypes of a function along, and says which places it left.
- `rename` in C finds the name of a definition that stands below its first line,
  as in `static size_t` and `run(..)` on the next, or at the end of a `typedef`.
- `rename` of a function in an object, `refine({ when: .. })`, names the field of
  the type that keeps the name.
- `rename` says so where it leaves something that only looks like another
  definition of the name. `shop::Box box;` in C++ was one of these.
- Constructors and destructors get the new name of their class: `Cog::~Cog` in
  C++, `factory Cog.of()` in Dart, `~Cog` in C#. With a second class of the name
  `rename` left them without a word.
- Types in quotes are uses in Python: `up: "Node | None"`, `cast("Node", x)` and
  `ForeignKey("Node")`. `rename` left them without a word.
- `rename a.java::value` of a method that an interface in the file and its class
  both have changes the two. It ended with `failed its postcondition`.
- `rename Draw::paint` changes the trait and all types that have it, and also
  works for its constants and types. Before, it was refused, or changed only
  the trait or only the type, which does not compile. The name that a trait of
  another crate asks for, like `fmt`, is refused with that reason.
- `before_action :load`, `send(:load)`, `private :load` and `map(&:load)` in Ruby
  are uses of `load`, `use Half;` in PHP and `include Half` make a class one of
  `Half`, and a field in Dart, Scala, TypeScript, Python or Swift fulfils what
  asks for a getter or method. `rename` left these places without a word.
- TypeScript: `title` in `<Card title="a" />` and `wait` in `run({ wait: 2 })` are
  uses of the field in the props of `Card` and in the parameter of `run`, also in
  nested objects, for `new`, methods, `forwardRef`, `memo` and `React.FC`.
  `rename` only listed them.
- `{ run }` with a function `run` for a field `run` keeps the name that does not
  change: `{ start: run }` or `{ run: start }`. One of the two was wrong.
- Python: a path in a string, such as `"shop.cart.total"` in `mock.patch` or a
  setting, and the names in `__all__` are uses of what they name. In Django that
  finds 1,260 more, so that middleware and backends no longer seem unused.
- `rename Store.Get Fetch` changes the methods that fulfil the Go interface, with
  their signature, too. Of a method alone it says which interface asks for it.
- `({ title }) => ..` is a use of `Props.title` in
  `const Card: React.FC<Props> = ..`, and listed where the type is not known.
- All signatures of an overloaded TypeScript method or function are changed.
  `rename` changed the first one of a method.
- In `a.size + b.size` only the `size` that is meant is changed, also where the
  type of `b` is not known, and the line is listed. `rename` changed both, or
  refused where the other type is in the project too.
- `"run"` in Python's `__all__` is changed with `run`, `[Tag]` in C# with
  `TagAttribute`, and `Lid` in Elixir with `App.Lid` where the file has
  `alias App.Lid`. They kept the old name.
- `Outer` is changed in `import p.Outer.Inner;`, and `Box` in
  `const Box: Make<Box>`. Both were left, which broke the file.
- A field that a subclass sets anew is renamed with that of its base class.
- `rename Cup.@size` works in Ruby, and says so where `attr_reader :size` ties
  the attribute to a method.
- `export { load as fetch } from "./api"` is changed with `load`. It was left as
  it is, which broke the module.
- In `let run = run(1)` the call is renamed and the variable stays, and so do the
  variables of loops, `catch` and `if let`, outside of which the name means the
  renamed function or field again.
- `rename` no longer changes `connection.alias` when the `alias` of another class
  is meant. It says that it may be meant.
- `rename` changes fields in Go, TypeScript, Kotlin, Scala, Dart and PHP, and
  `item.total` in Scala. Of a Java method and a field of one name it changes the
  one that is asked for.

### Browser

- `web assert` and `web wait` answer `NOT MET` when the page does not meet the
  condition. They said `FAILED — runtime reported an error`, as for a browser
  that broke. The exit codes stay.
- The examples in the help of nine browser commands stand on lines of their own.
- `web wait time:3000` and `web wait timeout:5s` are a pause. They went to the
  page as a selector and came back as a JavaScript syntax error.
- `web js "const t = document.title; return t"` gives `t`, and `await` works
  outside of a function, too. Both were syntax errors.
- An agent that writes a page to `/tmp`, which it may not, is told the path that
  it can write instead.

### Index

- The first index after an update to a new version takes a third of the time in
  a large repository, 15 seconds instead of 46 for Django.

## [0.4.11] — Not published, part of 0.4.12

### Navigation

- Every name of an import is in the graph: `from a import X, Y`, several imports
  of one Java or PHP package, `import a.{X, Y}` in Scala. Only one name of each
  was. Django has 6,700 more import edges, Gson 650.
- In Java, Kotlin, Scala, Groovy, C# and PHP an import means the type of the
  package it names. `import java.lang.reflect.Type` counted as a use of any
  `Type` in the project.
- `who-calls` lists files that import a name without using it otherwise, such as
  `pub use m::{P, Q};` and `export { X } from './a'`. It said `no callers`.
  With one name as with several: `who-calls A B`.
- `new Base()` in Java, C# and C++ leads to the class `Base` of that file also if
  it declares no constructor. It led to the constructor of another `Base`.

### Index

- The first question in a repository no longer fails now and then with
  `background index exited before successful publication`. The question looked
  whether the index was being written, at the moment the writer began.
- An index of an earlier version keeps the calls from C files to C++ after an
  update. Calls that an earlier update lost come back with this one.

### Rename

- A name in an `import { … }` that goes over several lines is renamed with the
  rest, in JavaScript and TypeScript, Scala and PHP. It stayed, and the file did
  not compile. In Scala and PHP such an import was not understood at all.

### Browser

- `web assert "text=X"` holds where `web wait "text=X"` does, also for a part of
  a longer text, and says so. `web find` and `web extract` still take the whole
  text of an element; if they find nothing though the page says it, they name
  the query that does.

### Update

- `greppy update` replaces `greppy-workspace-provider` as well if it lies beside
  the program.

## [0.4.10] — 2026-12-23

### Browser

- Web components and frames of the same site are part of the page: `observe`,
  `read`, every target, clicks and typing reach into them. Cookie dialogs built
  this way could neither be seen nor closed. A frame of another site is named
  with its address.
- PDF files are read as text, page by page, by `web open` and `web read`. Any
  file a click or an address leads to is stored under its name and the answer
  says where. Before, the page only said "Unknown content type".
- A link or script that opens a new window brings that tab to the front, and
  the answer says which tab is still open. Nothing used to report it.
- Typing and filling reach React and other frameworks; keys do what they do on
  a keyboard: Enter follows links and sends forms, Space ticks boxes, Tab moves
  the focus.
- `text=` picks the innermost element with these words, or the link or button
  around it, instead of failing on nested matches.
- A target that is not on the page fails after 6 seconds, not 30.
- `web read` without an address reads the open page as it is shown now.
  `web scroll` takes an element, a number of pixels, or `up`, `down`, `top`,
  `bottom`, and scrolls the inner area of applications that keep the page still.
- Several web commands at the same time wait for each other. Three of five used
  to fail with `runtime_unavailable`.
- Long work in one session no longer runs into lifetime limits: 256 page loads
  or 16 MB of screenshots and texts ended it. Stored pages and files are removed
  after a week, or earlier beyond 2 GB.
- Pages go on loading between two commands. They stood still until the next one,
  so waiting never helped and an agent asked again and again.
- `select`, `click`, `press` and `js` return the page with what they asked the
  server for, after at most five seconds: the reloaded list, or the file that a
  form is answered with. They used to show the page from before.
- A dialog that only says "please wait" is waited for, up to four seconds.
- `observe` and `js` name the files that arrived as well.
- `open` never takes the answer to a form that was sent before for its page.
- `wait text=TRUMPF` holds when the page has the word in a longer text, and says
  so. It used to wait ten seconds and fail.
- Clicks and all other actions take patterns: `click 'text~/^Turck GmbH$/'`.
- A page is freed as soon as the next one opens. Every page with an event
  listener, a timer or web fonts stayed in memory for good, a large one with
  about 100 MB, until its process was replaced at 1.3 GB.
- The renderer kept the drawing of every page ever shown, 12 MB for a long one.
  It goes with the page now, and freed memory is returned to the system: a page
  process that reads long pages stays at 255 MB, where it had 355 MB and climbed.
- A page process that has grown large is replaced before the session is refused.
- Downloads that take longer than 30 seconds are no longer cut, and pages that
  use many hosts load all of them; the 33rd connection used to get an error.
- A closed session gives back its network thread and socket.
- `web find`, `extract` and `wait` with a text name the element that says it, not
  `html`, `body` and all others around it, and no longer match scripts.
- Values and texts of several words need no quotes in the steps of `web do`:
  `fill @12 Turck GmbH :: click @14`.
- An empty answer with the type of a file, as consent pages send before they lead
  on, is not reported as a download, and the click waits for the next page.
- `web read` shows a long page to its end: every part names the command for the
  next one. It used to stop after 4,096 characters without a word about the
  rest. Parts of a long answer now end with a whole line.
- A command run by `greppy bash-smart` can call `greppy` also where greppy was
  started by its path and is not installed.
- An answer always belongs to the address asked for. When the page read before
  reloaded itself or moved on at that moment, `web read` returned that page with
  success, and every later answer was one page behind.
- `web read` waits up to five seconds for a page that is still empty because its
  scripts have not built it yet. It used to say that the page shows no text.
- Commands that start the browser together, or follow the session of an earlier
  run, no longer end with `session_not_found` or `session_not_owned`.
- `web read --json` of a long page names the command that writes the full text to
  a file. (#342)
- `web network api/search` lists the requests with these words in the address.
- `web wait --timeout 3000` pauses, and `web wait` alone lasts until the page is
  quiet. Both were refused.
- A list box shows the chosen option as its text, not all options in a row.
- A page that watches an element inside one without a box of its own
  (`display: contents`, common in Angular) no longer hangs. The engine looked
  for the surrounding box for ever: the page never answered, and one processor
  core stayed busy until the session ended.
- Several `web open` at once each get a tab, and a reference such as `@204` leads
  to the tab it was seen in. The second page took the place of the first, whose
  references all ended in `STALE_REF`. The tabs go when the next page opens, and
  a `read` or `search` beside an open page leaves that page as it is.
- A form or a click no longer fails with `client error (SendRequest)` when the
  server had just closed the connection that was kept open. It is sent again
  over a new one, as other browsers do.
- `observe` after a page that did not arrive shows the page that is still there
  and says what failed. It used to answer with the error alone.
- Servers without HTTPS see the reader until they have answered. The browser
  closed its side right after the request, which Go and nginx take for a reader
  who left: they broke off the work on the page. Answers without a length no
  longer take 30 seconds to end.
- A page whose scripts put a `body` into it later or parse HTML with a
  `DOMParser`, as many consent dialogs do, no longer counts as loading for good.
- `read` and `observe` no longer fail with a `SecurityError` when the page
  replaces its document at that moment.
- Two pages that the model opens in one answer stay open side by side, and so
  does a page beside a text that it reads.
- A click finds the shown button where the page holds a second, hidden copy for
  other window sizes, as Google's consent page does. It was refused as
  ambiguous.
- `http_status` of `web read` is the status of the page. It was that of the last
  picture or script, so a missing page or a check for bots passed as 200.
- One processor core keeps two pages where 2 GB of memory are free.
- `web session close` without an id closes the current session, as its help says.
  It was refused.
- A web command with too few arguments names the missing ones.
- A selector that is no valid CSS or XPath is refused as `QUERY_SYNTAX` at once. A
  click waited six seconds and said that nothing matched.
- Failed actions say what is wrong in words. `type`, `press`, `scroll`, `find` and
  `extract` printed the browser engine's internal record.

### Help

- `--help` of a command describes each of its options and names those that work
  with every command in one line. 150 options had no description, and the help
  of `web read` is a quarter as long as before.

### Update

- `greppy update` never goes back to an older release, and the static Linux file
  finds the newest release that has one. `--check` only says whether there is
  something newer; it was ignored, and the update went ahead.

### Agent

- A tool call that was cut off says why: the response reached its output limit,
  with the number of tokens, or the arguments ended too early. It used to read
  "tool arguments must be a JSON object", so the model sent the same again.
  Arguments with bare line breaks, or encoded twice, are read as they are meant.
  (#343)
- `greppy agent serve` delivers a checkpoint after every prompt again; every
  run with changes failed.
- `--append-system-prompt TEXT` adds instructions of the caller to a `greppy -p`
  run or an `agent stdio` session, after greppy's own prompt.

### Index

- An update after an edit is faster. On one core, a changed line in Django took 4.0
  instead of 9.6 seconds, and a new function 8.2 instead of 12.8. Definitions that are
  still there keep their place, and only the uses in the changed files are read.
- A changed `pub use`, `export … from`, `#include`, package name or re-export in
  an `__init__.py` reaches the files that go through it. They kept the callers of
  before until the index was built anew.
- With several agents at work a command waits up to five seconds for its turn to
  bring the index up to date. It used to fail at once when two others were at it.
- A new version keeps the embeddings and the definitions that did not change
  instead of computing the whole index anew.
- An index that was updated is the same as one made from scratch. Which of two
  definitions of a name a use belongs to depended on which one was read
  first, and a file such as `dict` passed for a module of the project.

### Editing

- `rename` changes `<Card/>`, `Box<string>`, `a.Item`, `a.Total()` in C#, `$a->total()`
  in PHP, `M::Item` in Ruby, `Item { .. }` in Rust and `export { Card };` like every
  other use. A key that only has the same name stays: `{ run: a.run }`.
- `rename` in Rust works for names with several uses in a function or on a line,
  in tests, in `use a::{X, Y}` and next to fields of the name. It used to refuse
  about half of all names. 200 random renames were checked by the compiler. Where
  the meaning stays open it writes nothing and lists the places.
- C and C++ files with macros are no longer refused as broken: `JNIEXPORT`,
  `Q_OBJECT`, `list_for_each_entry`, `TEST(A, B) {`, `__init`, X macros, and code
  whose braces are spread over the branches of an `#ifdef`. 21 of 30 common
  patterns could not be written. Every branch is checked for itself, and
  unbalanced brackets or missing operands stay refused. Of 416 C and C++ headers
  of a Linux system 191 were refused, now 26.
- Valid CSS, JavaScript, TypeScript, Rust and Bash that the grammars do not know
  is accepted: `@media (width >= 600px)`, nested rules, `import { x as catch }`,
  `type Event;` in an `extern` block, `${detail:+ ($detail)}`. 107 of 548 style
  sheets in use were refused, now 14.
- SQL, make, PowerShell, Tcl, Scheme, GLSL, Groovy, D and Verilog no longer
  refuse an edit over syntax. Their grammars reject up to three quarters of the
  files in use, PostgreSQL's `ON CONFLICT` for one. The receipt names the place
  the parser stops at.
- `greppy patch` deletes lines without leaving an empty one, changes a missing
  line break at the end of a file, and takes the place the `@@` line names when
  the same text stands in a file more than once.
- `rename` of a method changes its declarations in the class, its bases and its
  subclasses and the calls on objects of these. It used to rename the methods of
  the same name of other classes in the file and their calls as well. Calls on
  objects of unknown type stay and are listed.
- `rename` of a function follows the uses the index knows: the one of several
  functions of a name that is meant, its imports and re-exports, and its uses as
  an argument. `{ load }` becomes `{ load: fetchAll }`, so that whoever reads the
  object still finds its key.
- Functions in the `<script>` of Vue and Svelte components can be read,
  replaced, renamed and deleted by name.
- `a.py::work` means the file `a.py` where `lib/a.py` has a `work` as well.
- `replace` and `delete` change the definition that `read` shows. With several of
  one name in a file, `read` could print one and `replace` overwrite another.
- `rename` refuses a name that several unrelated definitions have, and says how
  to name the one that is meant. It used to rename all of them.
- `patch` takes diffs that create and delete files, all or nothing with the rest,
  file names with spaces and umlauts as Git writes them, files in Latin-1, and a
  diff inside a Markdown fence.
- `rename` says when the new name is already defined in the same place.
- Source files that are not UTF-8, such as old C, Java and PHP in Latin-1, are read,
  sketched and searched like all others, and edits keep their encoding. `read` said
  that there was no such symbol and proposed the same one.
- An empty `GREPPY_STORE_DIR` counts as not set, and `read-file` says that a file is
  empty.
- `replace` and `delete` refuse to drop another definition that stands on the same
  line. In `fn a() {} fn b() {}`, `delete b` removed both and reported success, and
  deleting a method of a class written on one line removed the class.

### Navigation

- Rust: calls in `assert_eq!(half(4), 2)` in the tests of a `lib.rs` or `main.rs`
  are found, and `use a::{X, Y}` imports `Y` as well, through the `pub use` of
  another crate, too.
- A `.h` file is read as what is written in it: C, C++ or Objective-C. All were
  read as C, so classes in C++ headers had no methods, `who-calls Shape.area` no
  answer, and a namespace was a function.
- `Box.area()`, `box/area`, `Box\area()` and `o::area()` lead to the `area` of
  that module, also behind an alias: in Elixir, Haskell, Elm, Clojure, PHP,
  OCaml, F#, Julia, Crystal, D, GDScript, Kotlin, C++ and TypeScript namespaces.
  With an `area` in two modules, both had "no callers".
- `Box` means the class together with its constructor in Java, C# and C++, and
  with its `@interface` in Objective-C. Every such name was "2 definitions" and
  took a second query.
- What a list, a map or an `Option` holds is known: `boxes[0].area()`,
  `boxes.forEach(b => b.area())`, `for (k, v) in boxes`, `if let Some(b) = …`,
  also for a list in a map. Rust, Python, TypeScript, Go, Java, Kotlin, C#, C++,
  Swift, Dart, Scala, PHP and Ruby. These were "possible callers" at best.
- What a function gives is known without a written type: `make().area()` after
  `const make = () => new Box()`, `def make(): return Box()` and the like in
  Python, JavaScript, Ruby, PHP, Kotlin and Scala, also from another file, for
  properties and for what a pytest fixture hands to a test.
- An import of a package of the same repository (`zod/v3`, `@org/ui`) is followed
  by its `package.json`, and a name through `export { z }`, `export { make as box }`
  and `const make = Box.create`. In zod the calls with a certain target went from
  2,728 to 5,611.
- Files that Git tracks are indexed although a `.gitignore` names them, such as
  generated code that was added on purpose. They were missing without a word.
- `using Fast = Table<int>` and `type Fast = Table` lead to the methods of
  `Table`, from other files, too. In Go, Swift, Dart and Python such a name is a
  definition now.
- Rust: `fs::File` and `io::Error` of the standard library are no `File` and
  `Error` of the project. Calls of `error.kind()` were callers of any type with
  that name.
- Objective-C sees the C functions and types that it uses.
- Zig: a struct, enum or union is a type with methods and constants, also one
  that a function returns, and a call on a value reaches the method of its type.
  `Box.area` was not found, and two types with an `area` were mixed up.
- A Git submodule and a worktree of a bare repository have an index. Every
  command failed there with "does not identify a primary checkout". Worktrees of
  a bare repository start from each other's index.
- A repository that somebody works in while it is indexed gets its index. It was
  built twice and then thrown away, so no query had an answer.
- Worktrees and `greppy -p` work below a path with umlauts or other letters
  outside ASCII.
- A definition that only moved keeps its embedding. One inserted line made every
  definition below it be computed again.
- Every definition of a file is in the index, also when several have one name:
  overloads, `Meta` of two models, `wrapper` of two decorators, methods of
  classes within classes, functions of two modules or namespaces. Only the last
  one was, and the others could not be found, read or changed. They are named by
  what they stand in, `Author.Meta`, `Author.Meta.label`, `outer.wrapper`,
  `a::run`, and overloads are counted: `over`, `over#2`.
- `read over` prints all overloads, and `who-calls over` the callers of each.
- Uses keep the type before the name: `Author.Meta` and `Book.Meta`, `Out.In`
  and `Two.In` have their own callers, also across files.
- Rust paths start in the module they stand in. `super::name()` within
  `mod tests` had no target, and neither had calls within an inline module that
  shares a name with another one.
- `struct node *next` and `enum kind k` in C and C++ are uses. They replaced the
  definition of the type, which `read` then did not show.
- The clauses of a function in Elixir, Erlang and Haskell are one definition, and
  a method is no longer listed a second time as a function.
- `impact`, `path` and `callees` go on behind every overload and behind each
  `#[cfg]` version of a function. The chain ended at all but the first.
- `read` shows definitions to their end and no further: Dart printed the first
  line alone, Fortran, Scala and Makefiles the start of the next one, C++
  templates began below `template <…>`.
- More definitions are found: fields that hold a function, `exports.low = …`,
  `Box.prototype.run = …` and generators in JavaScript and TypeScript, records
  and annotations in Java, local functions in C# and Dart, getters, setters,
  named constructors, mixins and extensions in Dart, macros in Rust, members in
  F#, classes and enums in PowerShell, types in Gleam.
- `who-calls` lists the uses of macros in C, C++ and Rust, and of types, enums
  and constants in 38 languages: in signatures, generics, casts and patterns.
  44 of 99 such uses had no result.
- Constants and enum members are found by their type or module: `Conf.LIMIT`,
  `Kind::One`, `conf.MAX`. Two types with a `LIMIT` each keep them apart. Class
  constants in TypeScript, Python, PHP and Dart, enum members in Kotlin, Swift,
  PHP and Scala, and constants, variables and type aliases of a file in C, C++,
  Go, D, F#, Julia, Crystal and Gleam are definitions.
- Classes that a variable or a property holds are classes, with their methods
  and bases: `const Box = class {…}`, `exports.Late = class extends Box {…}`.
- A Rust function in the body of a method is no method of the type around it.
- Where TypeScript has a type and a constant of one name, a use counts for the
  one it means.
- `search-symbol` takes the owner or the file before the name, as `read` does:
  `Cart.total`, `Cart#total`, `src/shop.py::Cart.total`.
- Lua modules: `util.run()` leads to the file that `require("util")` names, and
  `self:step()` to the table around it. Neither had a target. A method is found
  as `walk`, `M.walk` and `M:walk`.
- `schema.sql::users` and `api.proto::User` name a table and a message in a file;
  only functions, types and variables could be named that way.
- Rust calls on a field of `self` that is an `Option` find their target. (#204)
- `who-calls`, `callees` and `impact` know whose method a call means, in Python,
  JavaScript, TypeScript, Go, Java, C#, C++, Kotlin, Swift, Scala, PHP, Ruby and
  Dart. The type of the object comes from parameters, variables, fields, results
  of functions in other files, loops, lambdas, base classes and imports. Before,
  a method name that two classes share had no callers at all, and one that a
  library has, too, got the calls of the library. In okhttp 16,400 calls are
  resolved instead of 4,200, in gson 7,400 instead of 4,500.
- A call whose object has no known type is listed as a possible caller.
- A call in a chain over several lines is listed with its own line.
- Abstract classes in TypeScript and one-line classes in Kotlin are classes.
- Files that no command found before are now in the index: scripts without an
  extension by their first line (`#!/usr/bin/env python3`), `Dockerfile`,
  `CMakeLists.txt`, `Rakefile`, `Gemfile`, `Jenkinsfile`, and the extensions
  `.pyi`, `.mts`, `.cts`, `.hxx`, `.inl`, `.tpp`, `.zsh`, `.bats`, `.rake`,
  `.sbt`, `.bzl`, `.phtml` and others. Extensions count in any case.
- Vue and Svelte components: the functions in their `<script>` are found, with
  their callers, and so is their use in the markup.
- `who-calls` names the function around a call in Clojure, Crystal, D, F#,
  Julia, Objective-C, PureScript, R, Racket and Scheme, where it named the file
  or nothing. Erlang calls reach other modules, Objective-C knows plain
  functions and `.mm` files.
- Makefile targets, SQL tables and views, Verilog modules and Terraform blocks
  name who uses them. All Terraform resources were called `resource`.
- C++ modules (`.cppm`, `.ixx`): exported functions and types are found, and
  `import fmt;` is no longer a variable.
- Imports of Python, JavaScript and TypeScript lead to the file they name:
  relative ones, packages of a workspace, `index` files, `__init__.py`,
  `import *`, renamed names and re-exports. A function that several files define
  under one name now has the callers that import it.
- `who-calls` lists where a function is passed on and not called:
  `items.map(half)`, `route("/", half)`, `{ half }`, `method(:half)`, `&half/1`,
  in every language. Uses outside of any function appear as `<module>`; it used
  to answer "no callers" for a function used only there.
- Calls outside of any function count, in 45 kinds of files: a script's own
  lines, the values of fields and constants, `static` blocks. 19 of them had
  none. Every call of a function is listed, also the second one in Zig and R, and
  a use in a class body names the class.
- Of functions, types and constants that several packages or folders have under
  one name, each has its own uses, by package, import, `#include` or folder, in
  Go, Java, Kotlin, Scala, C#, PHP, Groovy, Swift, C, C++, R, Protocol Buffers,
  Solidity and Terraform. They had none, or the wrong ones.
- Go packages are told apart by their import path, also renamed ones, the one at
  the root of a module, and paths that end in `/v2`. The methods an interface
  asks for are definitions, and a call through it lists the types that have them
  all as possible targets.
- Terraform blocks go by their address: `aws_vpc.main`, `var.region`,
  `module.net`. Two resources called `main` could not be told apart.
- A field that a Rust struct literal sets or a pattern takes apart is used
  there: `Size { wide: 1 }`, `let Size { wide } = size`, `Kind::A { deep }`. In
  greppy's own source 4,500 uses were missing.
- `impact`, `path`, `trace` and `brief` take one overload by its number,
  `over#2`, and `impact` lists a caller of two overloads once. `trace NAME`
  works without `--symbol`.
- Data sets, database dumps and minified bundles are searched as text and have
  no definitions. A JSON file of 33 MB took 1 GB of memory to index.
- `read LIMIT` and other questions about a constant that several files define
  list all of them, not the first one alone.
- A local variable, a parameter or a label is no longer a use of the function or
  method that happens to have its name.
- Short definitions in Julia (`f(x) = …`) are functions, local variables in
  GDScript are not definitions, and a field access in Elixir is not a call.
- The index of a large project needs less memory and time. On one core Django
  takes 177 MB instead of 749 and 31 seconds instead of 35, zod 66 MB instead of
  247 and 4.7 seconds instead of 10.9; on four cores Django takes 214 MB instead
  of 1,299.
- The folders of the index and of the caches are readable by their owner only,
  whatever the umask says.
- Rust: the type of a receiver is followed through fields, function results,
  locks, lists, maps, iterators, closures, tuples, patterns, constants and type
  aliases, also from another file. `home.shared.lock().unwrap().ping()` is a
  caller of the one `ping` it means and no longer a possible one of all. In
  greppy's own source 9,133 calls and uses have a certain target now, and 2,083
  possible ones that were wrong are gone.
- A value of another file has the methods of its type: `reg.run()` is a caller
  of `Box.run` where `reg` is an imported constant, a package variable or a
  static field, in all languages with classes. In Python such calls were
  missing. Calls of the standard library, such as `os.path.join`, are no
  longer possible callers of a `join` in the project.
- Go: the second and third result of a function have their types, constants
  that follow `iota` have theirs, and so has `One | Two`.
- `z.int()` on an imported module is the function `int`, not a method of that
  name in the same file.
- `callees` lists what a call on an object of unknown type may reach, `path`
  shows a way through such calls marked `possible` where no proven one exists,
  and `impact` names the callers that may have callers of their own. The
  chain ended there without a word.
- Symbols may be written the way code writes them: `fill()`, Go's `(*Box).Area`,
  and an absolute file before `::`. `read-file` takes `--lines 10-20`, `--lines 10`
  and `src/a.rs:10-20`.
- C++ operators, conversions and destructors are in the index: `operator()`,
  `operator==`, `operator bool`, `~Box`. Calls inside them name them as callers.
- `search-pattern` searches for a pattern that is no valid regular expression, such
  as `func (`, as text and says so.

### Running commands

- `bash-smart` shortens the long lines of a short output: fifty lines of 800
  characters came to 42,000. The complete log is named above them.
- `greppy bash-smart` no longer reports printed source with `panic!(` in it as a
  failure. (#43)
- A CUDA build for GeForce RTX 50 cards alone sizes the shared memory for them.
- The local summary model starts again after a GPU fault instead of failing every
  request until it was restarted by hand. (#366)

## [0.4.9] — 2026-12-22

### What a run hands in

- Every `greppy -p` run ends with a commit, also one that only answered, ran
  out of time or had no repository. `greppy delivery list|show|accept|reject`
  handle it, `greppy delivery export` writes it for another machine, and
  `greppy -p "…" --on ID` continues from it.
- `--deliver` names the files that are expected, their JSON Schemas and a check
  command. greppy checks them and returns failures to the agent, at most three
  times unless `attempts` says otherwise. An unfinished delivery exits with 5.
- The `result` event of `--json` has a `delivery` with status, reason, commit,
  files and checks, whatever ended the run. See `docs/delivery.md`.
- A run with a deadline no longer retries a failing provider past it.

### MCP servers

- `greppy mcp add` registers a Streamable HTTP or stdio server once; every
  agent run can then use its tools with `mcp list`, `mcp describe` and
  `mcp call`. ACP clients can pass servers in `mcpServers`.
- A call is sent once. An unclear outcome is reported as such and is not
  repeated without `--again`. Tokens come from environment variables or files.
  See `docs/mcp.md`.

### Nothing to install

- greppy brings its own Git. Where none is installed it uses that one, for
  itself and for the programs an agent starts; an installed Git is still
  preferred. `GREPPY_GIT=builtin|system|PATH` chooses. Sparse checkouts need an
  installed Git and say so.
- Linux: the browser draws with a renderer that is compiled in and reads the
  font directories itself. libwayland, EGL, Mesa and fontconfig are no longer
  needed, and four fonts are included for a machine that has none. WebGL is not
  available this way; `GREPPY_WEB_RENDERER=system` uses the system's OpenGL.
- Linux: greppy and the browser can be built fully static, with the browser
  inside the greppy file. The release carries it as
  `greppy-linux-static-x86_64.tar.gz`: one file for any x86-64 distribution,
  whatever its C library. `greppy update` replaces it without curl or a shell.

### Agent

- Linux 5.19 to 6.1, such as Debian 12: the commands of an agent are now
  confined to its folder. They used to run without a sandbox there, because
  this kernel cannot forbid truncation; a system call filter does that now.
- Dependencies: `serde_json` 1.0.157, `url` 2.5.9, `cookie` 0.18.4,
  `curve25519-dalek` 5.1.0 and `p521` 0.14.1 close seven RustSec advisories
  (RUSTSEC-2026-0592, -0594, -0620, -0649, -0650, -0659, -0662).
- Linux: the workspace service gives up after five failed starts in a minute.
  When its program had been removed it was started every two seconds forever.
- Markdown files are no longer checked for syntax errors. `greppy write` used
  to refuse a file that ends with a heading.

### Small machines without a graphics card

- `greppy -p` no longer waits until the whole repository is embedded. On a
  processor it starts with the graph, and the embeddings follow in the
  background while the model answers. In a repository of 200 small files on a
  virtual machine with one core the first request to the model went out after
  about one second instead of after more than a minute.
- Embedding on processors with AVX2 but without AVX-VNNI, which is most
  servers, uses the fast kernels too. It is several times faster there and
  needs well under half the memory.
- Runs share the unpacked model and the embeddings. Each run used to unpack
  260 MB of its own and to embed unchanged code again.
- `greppy search` works in an agent run although no embedding daemon is up yet.
  The sandbox kept the command from starting one, so it failed.
- A run that changes nothing no longer marks a repository without embeddings as
  completely embedded.
- One-line descriptions by the summary model are off by default on a
  processor, where the model takes seconds for each and 1.7 GB of memory.
  `GREPPY_SUMMARIES_PER_COMMAND=12` turns them on. Known ones are still shown.
- Without a summary daemon a command gives up after the first attempt. It used
  to wait three seconds for each of up to twelve descriptions.

### Effort

- `--effort low|medium|high|xhigh|max` (or `GREPPY_EFFORT`, or `effort` in
  `agent-settings.json`) sets how much the model thinks, for `greppy -p`,
  `greppy agent` and ACP. Without it nothing is sent, as before.

### `greppy -p` starts without settings

- The model, its context length and its output limit are found by asking the
  provider; an unknown limit is learned from the provider's answer instead of
  ending the run. An empty folder is a valid starting point.
- Several runs may start at once on one machine: the scratch repository is
  published in one step, and a run uses a Base another run has published
  instead of waiting until that run ends. A finished run leaves nothing in the
  temporary directory.
- macOS: the default data root is `~/Library/Application Support/greppy`
  unless the workspace extension is mounted, so a start no longer asks for
  access to other apps' data.

- `greppy -p` goes on when the provider is slow to list its models. It used to
  end the run and to say that there was no gateway.

### Web commands

- A page whose script never returns no longer blocks the session: the engine
  process is replaced and the page is opened again.
- `goto` to an address with the path of the current page counts only when the
  new document has arrived. A busy old page used to be reported as the new one.
- `goto` returns once the page is readable and at most 8 s later; `still_loading`
  says that parts are missing. A host that did not answer is given 8 s, not
  30 s, when it is asked again within ten minutes. A request that went out on
  a connection the server had already closed is sent once more.
- `observe` lists only what can be reached. A click on something outside the
  page or under something else says so, and names the cover, instead of
  waiting 30 s.
- `web wait 5s` pauses. `web pw CODE` works from every directory. A chain may be
  one argument. Plain words are looked up as text.
- `web js` on a page whose security policy forbids outside scripts names the
  commands that work there.
- Pages are painted only during a command and 3 s after it.
- A runtime that is busy is waited for instead of being reported missing.
- `web search` and `web research` say when the search engine is turning queries
  away, and when to search again: after 40 s, later up to five minutes. That
  used to read `no results; use fewer or other words`, so an agent kept searching.
- `web read` says when a page has no text. `web network ""` lists everything.
  A browser that does not start names the reason.
- A page listing names each address once: unnamed and repeated links to an
  address that is listed anyway are left out and counted.

### Web runtime on small machines

- The runtime image is hashed once per file identity: a private per-user
  digest cache (`$XDG_CACHE_HOME/greppy/web-image-digest`, 0700, entries
  0600) replaces six full SHA-256 passes over the ~230 MB executable per
  `web do` plus `web runtime stop` (-15 % on one core).
- Runtime start-up is polled every 5-50 ms instead of every 250 ms.
- Content workers skip LLVM optimisation of llvmpipe shaders
  (`GALLIVM_PERF=nopt`; -18 % on the first round, same pixels).

## [0.4.8] — 2026-11-21

### Index and queries in daily use

- A read command (who-calls, callees, impact, graph-locate, search-symbol,
  brief, where-am-i, search, context) never hangs and starts no heavy work on
  a large repository (more than `GREPPY_AUTO_INDEX_MAX_FILES`, default 2 000
  files; `GREPPY_AUTO_INDEX=1` lifts the limit). Without an index it answers
  at once with `no_index` (exit 75) and names `greppy index .`; with a stale
  index it answers from the published one and says so (`stale_served`, a
  warning). Small repositories still index on first use; a read waits at
  most `GREPPY_QUERY_WAIT_SECS` (20) and leaves the work running. Symbol
  edits still wait for a current graph.
- `greppy index` builds the code graph only; `--with-embeddings` builds the
  embeddings as well, in the same command. No background job outlives it.
- The first index of a large repository from its sources runs under the
  host's build gate when one is configured; refreshing an index, or starting
  from another clone's, does not wait.
- A fresh clone that starts from another clone's index no longer rebuilds
  every Rust edge: 38 s instead of 322 s on a 21 960-file workspace.
- `impact --json` no longer loads the summary model; one command asks for at
  most 12 new summaries (`GREPPY_SUMMARIES_PER_COMMAND`). Detached index jobs
  and the model daemons run at lower priority.

### Navigation

- `greppy isolate <file:line|symbol>… [--json]`: the symbol at a place, its
  callers, what reaches it, what it calls and what it reaches, in one call.
- A call of an associated function of a type imported from another package
  of the workspace (`use wj_dock::{Dock, ..}; Dock::open(..)`) binds to that
  package's definition when the workspace has more than one type of the name.

## [0.4.7] — 2026-11-20

### Navigation

- `who-calls` lists every call site of a caller, not only the first; JSON
  hits carry `lines`.
- Rust: calls and references inside `tokio::select!`, `json!` and the
  `tracing`/`log`/`anyhow` macros are read as code. Receivers behind
  `Arc`/`Rc`/`Box`, `let x = T::open(..).await?`, `x.clone()` and
  `self.field` in closures resolve. Required trait methods are definitions,
  and `who-calls`/`impact` on an impl method include calls through the
  trait. A field read resolves to the field of the receiver's type.
- Rust: when two crates define the same `Type::method`, the crate of the type
  the caller imports wins. Names imported from `std` or another crate no
  longer bind to a project namesake.
- A call whose receiver type the source does not reveal is listed as
  `possible caller … receiver type not proven` instead of being dropped;
  `impact` says how many exist.
- TypeScript: object-literal arrow members and interface/object-type method
  signatures are definitions. Calls into the language's own library
  (`rows.filter(..)`, `Object.keys(..)`) no longer bind to a project function
  of that name.
- A file-qualified name with two owners is refused with the qualified
  spellings; text output prints `file::name` for every ambiguous definition.
- `brief` keeps multi-line `///` comments and JSDoc as written. `trace`
  without `--symbol` exits 64 with the correct spelling. `plus --path`
  scopes every signal, including literal hits under a directory.
- `search` without vectors answers with the retryable building status after
  10 s and keeps the job alive.

### Index

- A read-only query answers from the published index when host admission
  defers its refresh, and says that the answer predates the changed files.
  Symbol edits still refuse a stale graph.
- A refresh costs what changed, not what is stored: one integrity check
  instead of five, only the edges that differ are written, the structural
  spine is built in one transaction. On an 18 000-file workspace a refresh
  after a head change of a few files takes 75–107 s instead of 209–273 s.
  `GREPPY_PROFILE=1` prints every step.
- The structural refresh of a published index no longer waits for the host's
  build gate; greppy limits how many run at once (`GREPPY_REFRESH_SLOTS`,
  default 2, `0` restores the old behaviour).
- A fresh clone of an indexed repository starts from the other clone's index
  instead of a first index from the sources (`GREPPY_SIBLING_SEED=0` turns it
  off). The checkout records the adopted project name in `project.identity`.
- Extraction revisions moved (`greppy-extractor-rust-v3`,
  `greppy-extractor-js-ts-v2`): existing indexes re-extract Rust and JS/TS
  files once.
- The admission gate is told where an index job writes (`DEV_HEAVY_WRITES`).

### Coding agent, web runtime and workspace

- Per-model token compaction threshold from the reported prompt size (#319).
- Signed capabilities; repairs to web, inference and cached Go navigation
  (#325).
- Web: lower navigation/proxy overhead, POST bodies preserved (#330); each
  session-owned page is closed once (#350); bounded browser workflows (#355);
  an unconfirmed runtime stop is not reported as success (#373); native Web
  execution, C validation and command diagnostics (#377).
- Agent: mandatory Anthropic output bounds (#338); unused operator Cargo
  caches are no longer granted (#354); gateway response-body panic fixed
  (#361); scoped agent browsers start in the parent (#362); partial proposals
  survive gateway failures (#365); proposal publication, definition identity
  and literal source bodies are preserved (#374).
- Validation and measurement: completed validation candidates are reported
  apart from heartbeat liveness (#360); live process-family PSS without
  double-counting shared memory (#346); worker FD ownership kept across
  fork-exec preparation (#367); diagnostic replay, inference leases and
  sparse checkout coverage preserved (#363).
- C++ allocation operator call edit validation (#395). Workspace startup,
  index errors and Rustix hardened (#397).

### Security

- `libz-sys` 1.1.33 in the web runtime (RUSTSEC-2026-0544).

## [0.4.6] — 2026-10-23

### Coding agent (`greppy -p`)

- Repositories whose `.gitattributes` names a filter without a configured
  driver (tailscale: `go.mod filter=go-mod`) are no longer refused. Git
  leaves such paths unfiltered; only a filter with a `clean`, `smudge` or
  `process` command, or one marked `required` (Git LFS), still needs the full
  checkout.

### Index

- Files skipped by the size cap (reported as `skipped oversize`) no longer
  count as provider failures. Two generated `api-typedoc.json` files kept every
  mikro-orm index `unhealthy` although it was complete and fresh.

### Navigation

- `--kind struct`, `--kind class` and the new `--kind type` / `--kind
  interface` find Go types (`type X struct`, `type Y interface`) and the
  matching kinds of other languages. Before, `--kind struct` found no Go struct.
- `read pkg.Type::Method` (Go package-qualified, as `tg.Client::Method`)
  resolves the method instead of being taken for a file named `pkg.Type`.
- `search-pattern` takes grep's `-i` (ignore case) and `-A`, `-B`, `-C N`
  (context lines). They used to be rejected and cost the agent a turn.

## [0.4.5] — 2026-10-22

### Coding agent (`greppy -p`)

- A model response that carries hundreds of tool calls without arguments, or
  the same call over and over, no longer runs them all. The agent runs at most
  32 calls of one response, skips argument-less calls after the first and
  exact repeats, and tells the model in one line how many it skipped. The
  skipped calls do not stay in the conversation. Before, one such response
  (glm-5.3-flash emitted 9,022 empty calls in a second) sent every error
  message back to the model and made the run four times as expensive.

### Security

- Web runtime: rustls-webpki 0.103.16 and webpki-roots / webpki-root-certs
  1.0.10 (RUSTSEC-2026-0381, -0382, -0383: distrusted emSign intermediates).

## [0.4.4] — 2026-10-18

The first published release of the 0.4.3 line (the v0.4.3 tag was never
published as a release). Same contents as 0.4.3 below, plus:

- Release workflow: a missing summary-quality run no longer reads as
  "bound to null"; the release publishes without that evidence, as intended.

## [0.4.3] — 2026-10-16 (tagged, not published)

### Coding agent (`greppy -p`)

- Tool calls keep your `HOME` and package caches (Go modules, Cargo, npm,
  pip, …) unless the sandbox confines writes. Before, every call got an
  empty scratch: builds and tests failed offline and re-downloaded
  everything online.
- Reasoning returned without a signature (GLM, Kimi and other
  OpenAI-compatible models behind a gateway) goes back to the model on every
  turn. The model no longer re-derives the task each turn, which cut its
  output per turn by a factor of 1.6–3.
- One tool call can carry several commands: `{"batch": [[…], […]]}` runs them
  in order, and a failed edit stops the rest. Text results pipe into the next
  command (`search-symbol NAME | read -`). The agent prompt asks for both.
- The browser route lives in the agent's worktree. It used to land in your
  checkout, where it made `--apply` refuse the finished change.

### CLI

- `greppy update [--version TAG]` (alias `upgrade`) moves an installation to
  the newest or a named release through the verified installer and leaves
  your agent setup as it is. A package install updates through the package
  manager.
- Opt-in: `GREPPY_EDIT_IMPACT=1` adds dependents and tests to edit receipts,
  and `GREPPY_READ_RELATED=1` names the same-file callers and callees of what
  `read` showed.

### Packaging and security

- The .deb and .rpm depend on the libraries the browser runtime loads
  (fontconfig, wayland-client, EGL, mesa DRI, X11).
- rustls 0.23.46 in the browser runtime (RUSTSEC-2026-0346 to -0349).

## [0.4.2] — 2026-10-08

### Navigation and call graph

- Rust calls into inline `mod` blocks resolve again (a 0.4.0 regression:
  `crate::trace::f` inside `mod trace { … }` lost its callers), and calls
  across Cargo workspace member crates resolve.
- Calls resolve only within their language: a Java call is never bound to a
  TypeScript definition of the same name, and the same name in another
  language no longer hides the in-language match. Local aliases bind to their
  target; one field hop (`self.rule.apply_to_field(…)`) resolves when the
  field type is known; `Ok`/`Err`/`Some` never bind to user functions.
- Call edges for PowerShell, CMake, Erlang, Elm, Pascal, Common Lisp, Ada,
  Haskell (functions passed as arguments) and Fortran (the enclosing
  procedure is the caller); Ada `read` returns the whole body.
- `search-symbol` takes several names in one call and matches names
  case-insensitively. Multi-symbol `who-calls`/`callees` rows show the call
  line; `--limit`/`--offset` window plain-text rows like `--json`.
- `read S --lines A:B` reads a file range, like `read-file --lines`.
- Brackets in a qualified target's file part are literal
  (`api/[...path].js::loadState`).
- The index format is `greppy-indexer-v11`: existing indexes are rebuilt once
  after the upgrade so the new edges exist. `greppy index` on an unchanged,
  fully indexed checkout answers `index already current` at once.
- One JS/TS file the extractor cannot repair no longer makes a repository
  unindexable; it is skipped and counted in `index status`/`doctor`.

### Editing

- `--allow-syntax-errors` on replace-text, replace-lines, write, delete-lines,
  insert-lines and patch writes an intermediate state that adds syntax
  errors; without it the refusal names the next step (one `greppy patch`,
  or the flag).
- When OLD occurs a different number of times than expected, the refusal
  lists every site with its line and says `pass --expect N`; the nearest-OLD
  hint matches lines by similarity and also helps `--regex`/`--expect`.
  JSON keeps `matches` and adds `count`, `expected` and `match_lines`.
- `replace S --body` re-indents a heredoc body to the definition, keeps the
  file's line endings, and the receipt shows only the changed lines
  (`changed_span` in JSON).
- Rename receipts name the right lines when the new name is longer, and
  refusals point to live commands.

### Reliability

- `brief` waits through a cold summary-model load (up to 3 minutes) instead
  of returning without a summary.
- `diagnostics`, `doctor` and `workspace doctor` no longer report healthy
  repositories as broken (unsupported route/k8s edge classes, a fresh
  `cp -R` copy, an inactive workspace provider). `--device` rejects a backend
  the host cannot have; data directories are 0700 and databases 0600.
- bash-smart evicts its oldest retained captures instead of silently losing
  expand ids when the machine-wide store is full, counts one unittest failure
  as one error, and prints no partial-output line for empty output.
- Inference daemons are bound to the build that started them; a newer greppy
  never reuses an older build's daemon.
- The workspace provider releases a repository's watcher five minutes after
  its last workspace is removed (inotify leak). A workspace created sooner
  reuses the warm watcher and snapshot.
- Files that git calls clean but whose bytes differ from the Base checkout
  (line endings) are indexed from the working tree.
- Graph reads no longer wait for a deferred embedding job.
- The web runtime starts without `libwayland-client` (an install hint replaces
  the panic) and answers `starting` while its workers start.
- Diagnostics are written to stderr, never stdout.

### Release

- A tag release completes on hosted runners again; the CUDA package's
  inference acceptance runs on a GPU host (`tools/release_cuda_acceptance.sh`,
  `docs/releases/RELEASING.md`).

## [0.4.1] — 2026-10-07

0.4.1 includes the unreleased 0.4.0 line below and the changes in this section.
Production inference uses Metal on macOS and CUDA on Linux; FSKit stays optional
acceleration and the ordinary workspace backend provides the same agent behavior.

### Prompt for external agents

- The signed prompt (`AGENTS.md`, `greppy prompt --external`) now states that the
  task is a change to deliver: make the edits with greppy and verify them, do
  not stop at an analysis. Routing picks one compact command for the next step
  of the task. Without this, some models answered a bare issue with an analysis
  instead of a patch.

### Built-in coding agent (`greppy agent`, `greppy -p`, `greppy agent serve`)

- Every task runs in its own temporary copy-on-write worktree and ends as a
  proposal commit on `refs/greppy/agent/<run-id>`, the pull request. Its parent
  is the user's baseline including uncommitted work, so the proposal contains
  only the agent's changes. The worktree is removed once the proposal is saved,
  also when a limit ends the run (exit 5); it is kept only with
  `--keep-worktree` or after a failure without a proposal (24 h expiry).
- The commit message is the agent's final answer. An explicit `Title:` line, or
  else the line before `Status:`, becomes the subject; the answer is the body.
- One owner-approved prompt source renders the system prompt per mode:
  one-shot (`-p`), interactive (TUI), serve and ACP.
  `greppy prompt --mode one-shot|interactive|serve|acp|external [--json]` prints
  each rendering with its SHA-256; `greppy prompt --external` keeps the signed
  external contract.
- No fixed limits. There is no default turn cap; `--max-turns N` is opt-in and
  followed by one tool-free report turn. Tools have no fixed timeouts: the run
  deadline bounds them, and calls issued before the deadline get up to 30 s.
  Large tool output is folded behind `expand agent-output-ID` instead of cut.
- No-match searches and failing tests are normal results, not tool failures,
  and never trigger stop advice. A leading `greppy` in tool argv is accepted.
  Toolchain caches are redirected into the run's scratch directory, so package
  managers work inside the sandbox.
- Long sessions are compacted at complete exchanges into a model-written
  checkpoint; if a checkpoint cannot be saved, `-p` stops with an error.
  `--continue` and `--resume` restore the saved proposal into the new
  worktree, and the TUI refuses a live `/resume` that would not match the files
  on disk.
- Claude models get explicit prompt-cache breakpoints for system prompt, tools
  and history; other providers cache implicitly.
- The `-p` gateway check allows 2 s to connect and 15 s to answer and prints the
  cause when it fails.
- ACP mode still edits the client's folder in place; its prompt makes no
  worktree or pull-request claim.

### Fixes

- macOS: agent Base stores, Base build staging and retained `bash-smart`
  captures no longer require a separately mounted `/Volumes/tmp`; without one
  they use the normal per-user locations instead of failing.
- `replace-text`: when OLD matches nowhere, the refusal names the nearest
  variant (the lines that differ only in whitespace, or else the most similar
  lines) with its line range, its exact text and the `greppy replace-lines`
  alternative. Nothing is written.
- `bash-smart` no longer counts source lines such as `warn!(...)` in a
  `git diff` as warnings.
- The TUI prints why `--continue` or `--resume` cannot start instead of only
  "startup stopped".

## [0.4.0] — Unreleased development history (superseded by 0.4.1)

### Web tool for the agent, and worktrees that reuse the shared inference cache

0.4.0 is where the web-runtime line and the 0.3.x stability line converge.
Two things had to be true for this release: the built-in agent can drive a
browser through its own `greppy web` verbs, and a linked Git worktree never
re-embeds a repository the primary checkout has already embedded.

**Web tool (beta).** `greppy -p` and `greppy agent` receive the browser prompt
block from `assets/prompts/web-beta.md` via `include_str!`; the headless path
installs the attach token like the interactive one, and the runtime is started
by the unsandboxed parent before the tool children are sandboxed (macOS forbids
a nested sandbox). The owner-approved public `AGENTS.md` now carries the same
byte-checked browser block, so copying the canonical prompt activates the Web
tool for external agents without a second file or feature flag. The verb
surface remains beta and may change.

Measured on the fourteen-task set `greppy-web-tasks-v1` (five repetitions each,
one long-lived runtime): engine tier 70/70, CLI-chain tier 70/70, both up from
78 % and 64 % at the start of the campaign. The findings behind that climb:

- Synthetic input has a delivery receipt for every move, press, release, wheel
  and touch leg. A fresh WebView whose display list is not committed is
  repainted and the event resent (up to eight times); exhausted retries fail
  the verb instead of reporting success (findings 019, 034).
- `check` / `uncheck` are real confirmed clicks verified against the resulting
  state, so framework apps that bind checkbox state to native clicks see the
  change; the property-and-events path stays as fallback (finding 033).
- Enter in an eligible form field performs the HTML implicit submit (038).
- Wrapped inline links use a visible line box for click hit-testing, avoiding
  false overlay failures when the bounding-box centre falls between lines.
- Observation batches reference attributes after layout reads, avoiding a
  full layout for each actionable control on large pages. Label extraction
  stays inside the label subtree; an empty Magento label no longer sends the
  native text walker through unrelated nodes until the observation times out.
  Label associations are resolved without the native live labels collection,
  which can stall on Magento order-grid checkboxes.
- An expired session wall quota rejects ordinary operations without replacing
  the shared content worker or destroying other sessions’ live tabs.
- Action and read verbs accept the same selector forms: unquoted descendant
  CSS (`css=body a`) and the quoted wrapper (`css="body a"`) both work in
  `click`, `hover`, `wait`, `extract` and `find` (032).
- `:visible` / `:hidden` are stripped before `querySelectorAll` and applied
  as a box-size filter instead of silently returning an empty list (031).
- The session CPU budget is a delta from the session's own baseline instead
  of the worker lifetime, checked before and after each operation; a
  respawned worker resets the baseline (039, and the release-suite limit
  tests that only the after-check can satisfy).
- The controller waits for the next script instead of a 120 s idle clock
  that killed a live controller during session create/close cycles; the
  1000-cycle gate finishes with a `test result:` line again (027).
- Each content worker uses an explicit supervisor-owned Servo profile directory.
  Normal shutdown removes it, failed spawns roll it back, and the next
  supervisor reaps directories left by a dead owner instead of accumulating
  anonymous `clientstorage` trees in the system temp volume.
- The runtime removes its socket and attach token on shutdown and heals a
  stale endpoint on bind only after a connect proves nobody listens; a live
  runtime keeps its socket and the caller gets a real address-in-use error
  (040).
- A content-worker crash answers the in-flight call with the typed error
  `worker_restarted` (`retryable: true`, `next_action` set) instead of prose;
  the CLI forgets the poisoned session and reopens (030). A plain timeout no
  longer poisons every session.
- Same-URL navigation returns the fresh document, not the one it replaced.
- `greppy web screenshot --render-complete` waits for a complete render;
  the default returns the framebuffer immediately.
- Document-bound `@N` refs from `observe` resolve locators and expire with
  `STALE_REF` after navigation or DOM loss.

**Worktrees and the shared inference cache.** The immutable Base build for a
linked worktree runs `greppy index` as a child with `GREPPY_STORE_DIR` pointed
at a private staging directory. Models and the inference cache derived from
that root, so the child embedded every span again with an empty cache and
copied the embedding model into staging: 41 012 spans, 1 520 s on an M-series
Mac for a tree the primary checkout had fully embedded. The parent now passes
its shared root through `GREPPY_SHARED_INFERENCE_ROOT`; the same worktree
build takes 161 s and touches no model file. Abandoned staging directories
(`greppy-base-build-*`, `greppy-linked-base-checkout-*`, 44 of them holding
23 GB on one machine, reported by `cache status` as unmanaged) are reaped
after six hours at build start and by `greppy cache gc`.

**Store-CoW freshness.** Hidden and filtered Delta files carry a content
identity, so a metadata-only change no longer loops `graph refresh`; the
background refresh no longer reports an old snapshot as newly published;
overlay navigation uses indexed Base/Delta queries (`path` from >120 s to
under 6 s); a detached HEAD reports only the paths that actually drift.

**Persistent and remote-controlled agents.** `greppy -p --json` emits
newline-delimited session, text, tool, turn, error and terminal result events;
the result remains the final stdout record, including cancellation. Sessions
persist across `--continue` and `--resume` and have stable
`greppy://sessions/<id>` handles. `greppy agent sessions list|show|tail|path`
provides read-only transcript access. `greppy agent serve` hosts a headless
session on a per-user Unix socket, while `status`, `send`, `attach`,
`interrupt`, and `quit` act as clients; the interactive TUI exposes the same
control surface and visibly marks remote prompts. Socket ownership, size and
connection caps, slow-subscriber disconnects, cancellation and stale-path
cleanup fail closed. Windows exposes an explicit unsupported result for this
Unix-socket control surface rather than silently changing behavior.

**Web security hardening.** The embedded Servo runtime now honors its HSTS
preload database on first navigation instead of globally bypassing it.
Its HTTP client is locked to rustls 0.23.45, so a TLS 1.3 handshake
message that crosses an encryption-level boundary is rejected
(RUSTSEC-2026-0285); 0.23.43 accepted it.
`SubtleCrypto` is temporarily unavailable because Servo 0.5.0 reaches the
timing-vulnerable `rsa` 0.10.0-rc.18 RSA-OAEP private-key path
(RUSTSEC-2023-0071); `crypto.getRandomValues` and `crypto.randomUUID` remain
available. The API will be restored when the engine has a constant-time
backend. The policy proxy also admits at most 32 concurrent connections per
content worker and 128 per process, rejecting excess connections before an OS
thread is allocated.

### Agent session events

Interactive session JSONL now records additive `tool` and `turn` event lines
(start/finish/done/error) plus a `source` field on `meta` (`interactive` /
`headless`). Unknown or new line types still load without marking the session
recovered.

`greppy -p` persists a session in the same store, prints `session: <id>` as
the first stderr line, and accepts `--continue` / `--resume SESSION_ID`.
`greppy -p --json` streams newline-delimited JSON events on stdout; `greppy
agent --json` is rejected. The first SIGINT/SIGTERM cancels at a safe
boundary and still emits `result` with status `cancelled` and exit 130; a
second signal exits immediately.

### Agent session readers

`greppy agent sessions list|show|tail|path` reads persisted JSONL session logs
without starting the TUI or writing to the store. `list` is newest-first;
`show` renders the transcript; `tail --follow` polls every 200 ms until SIGINT;
`path` prints the JSONL location. Unknown JSONL types are ignored. Session ids
accept a unique prefix; unknown or ambiguous ids exit 2. Human `show`/`tail`
and client event rendering strip terminal control sequences from remote text;
`--json` stays byte-faithful.

### Agent control clients

`greppy agent status|send|attach|interrupt|quit` drive a live `greppy agent serve`
session over its control socket. Ids resolve like `sessions`; a session
without a live socket exits 3. Sockets use short hashed paths in a per-user
runtime directory so they fit the macOS Unix-socket limit; `sessions list
--json` reports the path. `send --wait` streams events until that turn
completes; without `--wait` it prints the queued prompt id and returns.
`attach` streams live events until Ctrl+C (exit 130).

### Session handles and the remote-control trust model

Sessions have a copy-pasteable handle, `greppy://sessions/<id>`, accepted
wherever a session id is (`sessions show|tail|path`, the control clients,
`-p`/`agent`/`serve` `--resume`) and reported as `uri` by `sessions list
--json`, `sessions show`, `-p --json` and `session/describe`.

The control socket's boundary is documented as the user account: any process
running as that user — including the agent's own tool subprocesses — may drive
a live session. Remote control is a collaboration channel between agents, not a
privilege boundary.

### Release-candidate corrections

- Agent browser directories no longer split shared inference endpoints and
  model-owner locks. Read-confined clients can resolve an existing private
  daemon directory without trying to change its permissions.
- A symlinked CLI resolves its bundled Web runtime beside the actual executable,
  not beside a launcher that may still have an older runtime installed.
- Failed Web starts retain private stderr diagnostics and report the selected
  executable and child exit status (or readiness deadline), rather than only
  reporting a missing socket.
- The browser prompt now uses `session create`, `script save --file` and
  `dom html`. It distinguishes successful action dispatch from verified page
  state. Regression tests check nested command paths, not only top-level verbs.
- The Web runtime daemon builds without the optional `content-runtime`
  feature again: the selector runtime it shares with the Servo content worker
  lives in an engine-independent module (the Linux sandbox gate had stopped
  compiling).
- Chunk-store segments are reconciled under the writer lock when a store
  opens. Before, a store opening while another process was mid-append could
  truncate that process's record and leave the shared store reporting
  "segment is truncated" for every workspace; the parallel-workspace
  performance gate exposed it. A regression test and a concurrent stress test
  cover the window.
- Module-qualified Rust calls resolve to the named module: `store::f()` no
  longer gets attributed to a same-named function in the caller's own file,
  and the module's function no longer shows up without callers.
- `read` refuses a still-refreshing graph with a temporary failure instead of
  pairing current bytes with a stale span; the navigation tests pin both the
  publishing and the held-refresh case with synchronised failpoints.
- The browser prompt documents `greppy web endpoint` (an options-only
  refusal on a separate release track); `endpoint start` never existed.
- The inference client keeps reading a daemon response after the daemon
  has closed its side. macOS rejects re-arming `SO_RCVTIMEO` on a
  peer-closed Unix socket with EINVAL, and the frame reader re-arms it
  before every chunk since 0.4.0's deadline binding; on a cold index
  16-26 % of embedding batches were dropped as transport failures, the
  index job ended failed, and the summary-quality release gate stayed
  unhealthy. A regression test covers the buffered multi-chunk frame.
- The macOS FSKit adapter now reports the core's failures to the kernel as
  POSIX codes. A lookup of a name that did not exist yet surfaced as EINVAL
  instead of ENOENT, so `open(O_CREAT)` never reached create and no new file
  could be written into a workspace; the agent failed at its private Git link.
- The FSKit adapter decodes the core's kebab-case node kinds. Every listing of
  a workspace directory had failed inside the extension (`ls`: "Invalid
  argument"), and the agent aborted with an incomplete workspace inventory.
  An FFI test pins the wire format the Swift decoder relies on.
- The FSKit volume keeps extended attributes in memory for the lifetime of the
  mount. Without that, macOS stored its provenance attribute as AppleDouble
  `._name` files inside the workspace, which git saw as untracked and the
  agent's finish could not stage. Symlinks are presented with read
  permission; macOS refuses `readlink` on a mode-0 link.
- A path created and removed again inside a workspace is no longer reported
  as a change. The agent's self-check writes and removes `.greppy-selfcheck`,
  and `finish` then ran `git add` on a pathspec that matched nothing, ending
  every run with exit 3 after a correct answer. Removing a baseline file or
  directory still counts as a change.
- The FSKit adapter moves its cached items along with a rename. An item
  replaced by an atomic write (temp file renamed over it) kept pointing at
  its old, unlinked inode and answered `getattr` with ENOENT, which the
  kernel reports as ENODATA ("No message available on STREAM"); git could
  not stat the file and the agent's finish failed. A renamed directory kept
  answering for its old path, so lookups relative to it and its removal
  failed with ENOENT (`rm -r` after `mv`); the item and every cached
  descendant now follow the rename.
- Renaming a directory that was created inside a workspace keeps it
  reachable. The core moved only the directory's contents and left no entry
  at the new name, so `ls`, `rmdir` and `rm -r` of the renamed directory
  failed with ENOENT on every platform. Directories from the repository were
  not affected.

These corrections do not replace the required real-device, parallel-agent or
exact-SHA release gates. The macOS device acceptance (setup, doctor, kernel
file operations inside a workspace, two agent runs and the bench) was run on
the notarized build of every candidate above.

### Known limits

1. **macOS requires an approved file-system extension.** `greppy workspace
   setup`, and therefore `greppy -p`, require the “Greppy Workspace FS” system
   extension to be enabled once under System Settings › General › Login Items
   & Extensions › File System Extensions. Replacing or updating the app bundle
   can require approval again. `workspace setup` detects missing or stale
   registration before mounting and opens the settings page. A checked switch
   or an enabled `pluginkit` record alone is not proof of readiness: the actual
   mount must succeed and `workspace doctor --json` must report healthy. If
   macOS still reports the module disabled, retain that diagnostic rather than
   repeatedly replacing the app. Earlier notarized builds were mounted on
   macOS 26.2; each final release bundle still needs its own device acceptance.

2. **0.4.0 publishes macOS and Linux, not Windows.** The private WinFsp
   fork still requires an HLK-tested, Hardware-Dev-Center-signed driver and
   catalog, plus an Authenticode certificate. Those signing secrets are not
   configured, so the release workflow skips the Windows build and
   clean-package legs instead of failing the macOS and Linux publish. The
   Windows asset group is published only as a whole, and only when every
   signing secret is set; a partial group is still an error, and a present
   secret set still fails closed on an unsigned or unbound driver. The Web
   tool is not included on Windows; its linked runtime follows in a later
   release.

3. **Six tests use debug-only fault or certificate injection.**
   `GREPPY_WEB_TEST_IGNORE_CERTS`, `GREPPY_TEST_BASE_SUMMARY_FAIL`, and
   `GREPPY_TEST_INDEX_FAILPOINT` are honored only with debug assertions.
   Consequently,
   `extra_http_headers_are_sent_on_goto`,
   `route_continue_sends_extra_headers_on_http_and_https`,
   `greppy_p_aborts_before_model_turn_when_base_preparation_fails`, and
   `index_agent_worktree_fails_closed_when_base_summary_cache_publication_fails`,
   `committed_task_delta_status_uses_base_union_across_worktrees`, and
   `overlay_matches_full_private_index_for_dirty_deleted_renamed_and_untracked_files`
   are expected to fail when the test harness itself is compiled in the
   release profile; all six pass in the debug profile.

4. **Task T12 depends on external resources.** The T12 case in the Web task
   set loads external resources and is environment-dependent in long runs.
   The reference runtime exhibits the same behavior.

5. **The set-content oracle needs its pinned Playwright browser.**
   `oracle_matches_playwright_chromium_on_setcontent` requires the cached
   `chromium-1234` runtime. A machine with only `chromium-1223` reports a
   missing test dependency; with the pinned browser installed, the test
   passes.

6. **The macOS FSKit performance runner is not attached.** The exact-SHA
   three-platform CoW performance set needs a self-hosted runner labeled
   `greppy-fskit-performance`. That runner is not registered, so the job stays
   skipped. A skipped or absent result does not block the 0.4.0 publish. A
   completed failure of that job still does.

## [0.3.4] — 2026-08-30

### Worktree indexing and agent feedback fixes

- Embedding and summary results are now cached user-wide by the complete
  model/prompt/task/input contract. Linked worktrees and portable CoW agents
  reuse exact content instead of re-embedding it in each private Store; only
  changed Delta documents consume inference.
- Warm embedding reuse now reads and touches the user-global cache in bounded
  transactions and imports each vector batch into a new Base with one Store
  transaction. Token-length-only rows are evicted before expensive vectors,
  and concurrent cache-writer contention cannot turn a valid hit into a new
  inference request. Live index status reports local reuse, global hits and
  genuine inference misses separately.
- Store-CoW embedding counting and indexing now page the writable Delta table
  directly. They no longer sort and deserialize every immutable Base node only
  to discard it afterward, eliminating long zero-progress
  `counting_embeddings` phases for small worktree deltas.
- Exact token sizing uses the lightweight tokenizer in the indexing client
  while all heavyweight model inference remains in the shared supervisor.
  First-use indexing no longer serializes one daemon request per candidate
  span before its first embedding micro-batch, and status reports
  `counting_embeddings` instead of freezing at a false `loading_model` 0%.
- Indexing and `bash-smart` no longer load EmbeddingGemma inside each client.
  All heavyweight embedding work goes through one user-scoped daemon endpoint
  per device/model contract, with document micro-batches, round-robin client
  scheduling and no queue-capacity rejection. There is no local heavyweight
  fallback during daemon startup or contention.
- The inference protocol is versioned into the daemon endpoint identity, so an
  on-the-fly binary replacement starts a compatible daemon while an older idle
  daemon drains and exits instead of receiving a request shape it cannot
  understand.

- Ordinary linked Git worktrees now share one immutable, Git-tree-bound Base
  index and publish only their committed/dirty private Delta. The binding is
  persisted per worktree, stays pinned when the primary checkout advances,
  and later worktrees reuse a verified Base without another checkout or full
  repository walk.
- Tracked Delta paths intentionally excluded by discovery policy (for example
  `.gitattributes` or `.github/workflows/ci.yml`) now persist both metadata and
  content identities without entering the code graph. Metadata-only changes
  therefore fall back to the content hash instead of starting a false
  Store-CoW freshness loop. Freshness validation also excludes structural
  Folder nodes from its file-owned private-path invariant.
- A stale query joining a background refresh now waits through the launcher's
  pre-lock window. It no longer mistakes the still-existing old graph for the
  new publication, prints `graph refresh published`, and immediately retries
  against the same stale generation.
- Store-CoW visibility diagnostics now report the exact symmetric difference
  between the indexed and live Delta manifests. A detached-HEAD move no longer
  labels every Base-relative path as changed when only one path differs.
- Typed caller/path traversal now constrains each Base/Delta edge layer by its
  indexed logical endpoint before composing visible node ids. It no longer
  scans the complete overlay edge view once per BFS node, and call-site lookup
  reads only files reached by candidate paths instead of sorting every raw
  edge in the project. `path --code` now explains that path is call-site-only
  and gives the exact `greppy read SYMBOL` recovery; the agent contract no
  longer advertises that unsupported combination.
- `index status` is lock-free while an index writer is active and reports the
  foreground phase, completed/total spans and ETA when available. Semantic
  search against an incomplete embedding generation now returns temporary
  exit 75 with an explicit `index status --json` retry condition.
- Cold graph builds publish real discovery, extraction, graph-write and
  structural phases with phase-local file/folder/edge counts. Structural
  edges are committed in one transaction instead of one transaction per
  edge, removing the multi-minute structural tail on large repositories.
  Active work is no longer mislabeled as stalled at zero percent. Cold model
  loading uses its own bounded stall threshold rather than the ordinary
  two-minute graph threshold. A linked worktree waiting on
  another immutable-Base publisher now stops after a bounded five seconds
  with exit 75, the exact builder-lock path and retry guidance instead of
  blocking silently in `flock` under the stale `preparing_base_checkout`
  phase.
- Immutable-Base publication no longer synchronously generates thousands of
  derived text summaries. The fully validated graph and embeddings publish
  immediately with a model-bound empty summary cache; requested summaries are
  generated lazily in the private workspace cache. A busy summary daemon can
  therefore no longer discard an otherwise healthy Base, and genuine Base
  failures persist their exact terminal error in `index status --json` instead
  of the generic `background index exited before successful publication`.
- First-use graph navigation starts indexing as one observable background job
  and waits at most two seconds for publication. Large repositories therefore
  return retryable exit 75 instead of hiding an unbounded index walk. Job state
  is published before process launch, immutable-Base child progress is relayed
  under the outer owner PID, and a status record with no update for two minutes
  is marked potentially stalled with bounded recovery guidance.
- Stale graph navigation no longer hides model loading or a large full-store
  rebuild inside `read`, `who-calls`, or another query. Vector-backed and large
  stores start one observable background refresh and return bounded retry
  guidance; small graph-only edits retain fast inline healing.
- `bash-smart` now emits a liveness heartbeat after 15 seconds of silent child
  execution and once per minute thereafter, including the direct child PID and
  elapsed time, so active `cargo`, `rustfmt`, and test runs are not mistaken for
  dead wrappers while their output is being compactly captured.
- Background first-use indexers run in an independent OS process group (and a
  detached no-window class on Windows), so an agent runner can return the
  bounded retry response without its process cleanup killing the cache build.
- A foreground `greppy index` now prints an immediate `preparing_base` line
  with its PID and the exact nonblocking status command, so a cold build on a
  large repository is never indistinguishable from a silent orphaned process.
- `bash-smart` no longer opens writable graph-pack storage while an indexer
  owns the workspace lock; the requested process starts immediately and only
  optional expansion storage is skipped. Implicit grep pipelines now allow a
  five-second producer-start window, preventing loaded but valid producers
  such as `ps` from being misreported as missing stdin.
- Exact `read-file --all` and `read-file --lines` operations no longer open or
  migrate the graph store, so they remain available during concurrent first
  indexing and cannot collide with the indexer's schema publication.
- Paginated `read-file` creates only its small continuation-pack store on a
  cold repository; it no longer starts a graph build or embedding job merely
  to return the next-page handle. Exact reads resolve the repository once and
  derive graph identity lazily, avoiding repeated filesystem walks under load.
- Linked-worktree root validation is structural on Windows and accepts the
  equivalent long-path/8.3 spellings emitted by the OS without weakening the
  rejection of real partial-subdirectory indexing.
- Literal-search text rows emit lossless qualified locators accepted by
  `greppy read`; enclosing provider nodes no longer produce a short name that
  cannot be read back.
- Edit verification selects a local verifier for the touched language instead
  of an unrelated root manifest, streams start/still-running/final state,
  never downloads a checker, and terminates the verifier process tree at a
  bounded timeout with an actionable direct command.
- Grep/rg passthrough tolerates realistically delayed pipeline producers. An
  explicit `-` remains the unbounded, byte-exact contract for slow producers,
  while an idle implicit stdin still fails with bounded recovery guidance.

### Portable Chunk-CoW agent workspaces (0.3.4)

`greppy -p` now has one fail-closed workspace path on macOS ARM64, Linux
x86_64, and Windows x86_64. The 0.3.3 Rift/native snapshot backends, Git
worktree fallback, `--workspace-backend`, and `--fresh` are removed from the
current build. The portable Rust core stores fixed 1 MiB BLAKE3-addressed
chunks in append-only segments and keeps namespace manifests, tombstones,
redirects, references, and recovery journals in SQLite WAL.

The initial view combines a pinned Git commit with a double-validated immutable
snapshot of staged, unstaged, deleted, and untracked paths. Ignored files and
build caches are excluded. Merge, rebase, cherry-pick, submodule, Git LFS, and
arbitrary checkout/smudge-filter states fail before model startup. Partial
writes replace only touched chunks; private Git indexes, refs, and new objects
remain isolated while existing objects are read-only.
Dirty-baseline hardlink identity is now double-captured and hashed. Proposal
metadata stores canonical hardlink groups, binds them into the proposal commit,
and restores real shared inodes through crash-safe apply instead of degrading
them into byte-identical independent files.
Proposal staging hashes each hardlink group once and explicitly writes the
same blob to every corresponding Git index entry. This avoids platform-specific
Git stat-cache shortcuts from producing a commit whose tree disagrees with the
bound hardlink topology.

New `workspace setup`, `workspace doctor --json`, `workspace status --json`,
and `workspace gc` commands manage one persistent per-user provider mount.
Linux uses FUSE3 and installs a restartable systemd user service; macOS 15+
uses a bundled FSKit app extension with a minimal Swift system boundary and a
RunAtLoad LaunchAgent that revalidates setup after login. These per-user
registrations are published atomically without following existing symlinks.
The Windows package remains diagnostic until the selected signed transport
can forward real hardlink operations to Greppy's Rust provider; unchanged
WinFsp 2.1 does not satisfy that contract. Adapter failure has no hidden
native fallback. Concurrent provider and CLI opens wait for short SQLite-WAL writers
instead of failing nondeterministically with `database is locked`.
Control and mounted provider manifests now bind the same immutable identity and
capability set while validating their independently refreshed heartbeats
separately; a healthy adapter is no longer rejected during the unavoidable
cross-file heartbeat publication window.
Committed Git trees are exposed with traversable virtual directory modes;
their type-only Git mode is never mistaken for filesystem permissions. A Base
builder compares source and mounted inventories before indexing and verifies
the final `file_state` row count before publishing `COMPLETE`, preventing a
root-files-only index from becoming a reusable false-success Base.

Release eligibility additionally requires one exact-SHA performance set from
the real Linux FUSE3, macOS FSKit, and Windows provider mounts. A shared
fail-closed verifier rejects missing platforms, mixed commits, dirty builds,
relaxed thresholds, or any failed latency, storage, parallelism, or toolchain
gate.

Dirty-based proposals record the pinned commit as parent but expose only the
initial-snapshot-to-final patch. `greppy agent apply REF` verifies the exact
baseline hash, preserves the existing Git index, applies only the agent delta,
and journals backup/recovery state. Ordinary cherry-pick is not advertised as
safe for dirty-based proposals.

Proposal publication and apply now use a shared, OS-backed exclusive lease per
canonical repository. Fsync-bound publication journals recover an interruption
between baseline ref, pinned proposal metadata, and the public proposal ref;
apply journals recover a process death after visible path materialization while
leaving the Git index byte-identical. Active operations are never mistaken for
crashes, and symlinked, foreign-repository, or metadata-mismatched journals fail
closed. The exclusive recovery opener also runs SQLite quick and foreign-key
checks over namespace and chunk metadata before restoring a healthy marker.

Agent Base prewarming is now fail-closed as well: a graph, embedding, summary,
manifest, or publication failure aborts `index --agent-worktree` and `greppy
-p` before the first model call instead of silently switching to a private
Store and returning success. Summary inference deterministically bounds very
large individual source spans while retaining the complete span for cache
identity and Base-completeness checks. The regression fixture is the exact
30,716-byte EODAG JSON input that exposed the CUDA prewarm failure. Explicit
`--device` and `--no-gpu` selections are preserved by the internal immutable
Base build instead of being silently replaced by automatic device selection.

`bash-smart` now applies leading `VAR=value` tokens to direct argv commands,
rejects unquoted shell syntax with an actionable quoted-command example, and
uses Bash pipefail for quoted Unix pipelines so a failed producer cannot be
masked by a successful `tail` or `grep`. Windows pipeline scripts are rejected
until an equivalent fail-closed status contract exists.

The Windows conformance gate remains fail-closed: official unchanged WinFsp
2.1 does not implement hard links, while the 0.3.4 workspace contract requires
them. No Windows release is eligible until the provider substrate satisfies
the same hard-link semantics as Linux and macOS; the test is neither skipped
nor emulated with a full file copy.

`index status` now distinguishes an active foreground or first-use index build
from a missing index before the first atomic snapshot is published. It reports
`status=indexing`, `writer_active=true`, actionable wait guidance, and temporary
exit 75 instead of the contradictory `no_index` response that told agents to
start a second indexer.

### Web runtime and next feature line (0.4.0)

The 0.3.x line after 0.3.4 is reserved for bounded stability fixes. Interactive
web-runtime work and subsequent feature development converge on **0.4.0**;
there is no separate 0.3.5 web feature release. The current source remains an
experimental web-runtime spike until its own gates below are green; this is
not a Playwright-compatibility claim.

- The terminal UI now uses Ratatui 0.30.2 and one aligned Crossterm 0.29
  runtime. This removes the transitive vulnerable `lru` 0.12 implementation
  (GHSA-rhfx-m35p-ff5j) in favor of 0.18.3 without changing Greppy's TUI API;
  the complete CLI test suite and Clippy remain green.
- Synthetic pointer input now has an engine receipt for every move, press, and
  release. A fresh WebView whose display list is not yet available is repainted
  and retried instead of silently dropping the event; exhausted retries fail
  the command explicitly. This separately fixes the long-lived-runtime input
  loss tracked as Fund 034.
- Pressing Enter in an eligible form field now performs the HTML implicit-submit
  action through the native input path. This is the distinct Fund 038 fix and
  is not attributed to the pointer-delivery retry above.
- `web.check` and `web.uncheck` now use the same acknowledged native activation
  path as `web.click`, verify the resulting checkbox state, and fail explicitly
  if activation did not take effect. This fixes Fund 033: DOM state and page
  application state can no longer silently diverge because checkbox events were
  skipped; an already-matching state remains an intentional event-free no-op.
- Web-runtime release evidence now binds the exact source commit, records a
  dirty-tree bit and rejects production signing from a dirty checkout. The
  built runtime itself is inspected for the separate Fund 034 and Fund 038
  contracts, while a dedicated exact-SHA gate requires three serial passes of
  the complete session-daemon suite instead of treating one load-sensitive
  failure snapshot as a stable defect list.
- Worker bootstrap now duplicates both capability and protocol sources above
  their reserved child descriptors before `dup2`. Their allocation order can
  therefore no longer alias descriptor 3 or 5 and intermittently replace the
  protocol socket with the capability stream, which previously surfaced as a
  broken-pipe supervisor exit in repeated session-daemon runs.
- Actionability event-loop pumps now cancel late JavaScript evaluations with a
  monotonic document watermark and reclaim each temporary token before the
  operation returns. A timed-out evaluation can no longer recreate a token
  after cleanup and make a later locator action fail nondeterministically.
- Cancelling the interactive agent during its visible startup phase now returns
  exit 130 deterministically. The terminal UI's cancellation result is no
  longer discarded in a race with a worker that can finish cleanly first.
- An ordinary web action deadline now returns the public timeout error (exit
  35) with a partial artifact without poisoning the session. A follow-up run
  on that same session succeeds instead of reporting the internal
  `Failed -> Busy` transition previously tracked as Fund 030.
- Release artifacts now carry the stamped web-runtime distribution beside the
  CLI on macOS, Linux, and Windows, including its executable, checksums, SBOM,
  provenance, coverage manifest, and signature-state marker. Package smoke
  tests resolve that exact sibling distribution through `web doctor`; Windows
  uses the native `web-runtime.exe` member instead of a Unix-only filename.

Local gates landed in this stream (exact tests, not inventory shrink):

- Layout actionability pumps the Servo event loop between samples. A moving
  locator target times out with `failed_check=stable` and is not clicked;
  a later-stable target is clicked only after two matching samples. Pump
  tokens are worker-owned monotonic nonces. Leftovers are reclaimed on the
  next engine call and after a successful wait. Repeated timeout cycles then
  recovery must leave `window.__greppyPump*` empty (`locator_click_waits_for_actionable_target`).
- The requested action timeout is preserved. Controller RPC adds explicit
  watchdog headroom so the engine can return the named actionability error.
- Closed Page, Context, and Browser throw `object_disposed`. `context.close`
  disposes descendant pages; sibling contexts stay live. Server-side
  `params.generation` is compared against stored Live/Disposed generation
  (`closed_page_and_browser_throw_object_disposed`).

Keyboard `type` / `insertText` / `press` follow a measured Chromium oracle
(isolated from fill/click setup): `insertText` is
`beforeinput` → `textInput` → `input` (no key events); `beforeinput.preventDefault`
blocks mutation; `keydown.preventDefault` still emits keyup on `type`. Remaining
gaps (IME, `isTrusted`, full layout, repeat, mac editing commands) stay
unsupported rather than claimed (`keyboard_down_and_up_are_separate_events`).
`Page.setViewportSize` stays fail-closed, including the current 800×600 size,
because the Servo renderer does not resize (`set_viewport_size_is_unsupported`).
Nested `frameLocator` / `childFrames` stay fail-closed. Child `Frame.tap` stays
on the touch path, not click.
`GREPPY_WEB_FIXTURE_URL` is no longer a silent CLI production path.
`Page.waitForFunction` / `Frame.waitForFunction` / `Locator.waitForFunction`
wait inside the content worker while pumping Servo (no 20ms controller poll).
`hydrated_spa_wait_for_function_sees_async_dom_update` requires the wait to
outlast an 80ms page timer and to run script-interval ticks.
Non-macOS workers refuse to start unsandboxed instead of `Ok(())` with no profile.
Engine RPC and content-worker action timeouts parse JSON integers and V8
`f64` numbers (`timeout_ms_from_json`); invalid values use the default and
the result is clamped. `page.waitForFunction({ timeout: 250 })` therefore
returns `timeout: waitForFunction` instead of racing the controller watchdog
(`timed out after 250ms`). Default `polling: 'raf'` follows pure JS heap
state (no DOM mutation required); the waiter is a chained rAF plus one
completion nonce, one slot-read, and cleanup on every path.
Relative ESM modules are a supervisor-mediated capability: the canonical
entry file's parent is a bounded script root, staged into an isolated
per-request temp path, with symlink and parent-directory escapes skipped
and deleted after the run. Host filesystem and Node builtins stay denied.
CommonJS `require("playwright")` is granted; `require("fs")` stays denied
(`relative_esm_inside_script_root_is_granted`).
JSON modules under the staged script root are granted only with
`with { type: "json" }` (`json_module_inside_script_root_is_granted`);
absolute `file://` JSON imports stay denied.
`Page.waitForEvent` for `pageerror` / frame / `requestfailed` /
`requestfinished` / `request` is controller-side `once` plus a one-shot
timeout, not a 20ms poll. After `goto`, network settlement waits on the
content-worker Condvar (`page.waitForRequest`) instead of raster-polling.
Sensitive artifact manifests omit model-facing `text`/`html`/`bytes` and
keep digest/path/label (`sensitive_model_facing_ref_omits_raw_bytes_and_keeps_digest_path_label`).
Claimed-entry source receipts live under `contracts/web-runtime/receipts/`
and must not set inventory `behavior:passing`.
Linux Landlock live deny and same-image `fexecve` stay OPEN until an
ubuntu-latest job log shows the deny/fexecve path. The reproducible gate is
`.github/workflows/web-runtime-linux-sandbox.yml`. Preliminary Linux
container evidence uses `rust:1.93-bookworm`; the pinned 1.95/Ubuntu-CI
receipt remains OPEN.

Debug `cargo test` / `cargo build` copies digest-verified GGUF/tokenizer
files from compile-time repo paths instead of `include_bytes!` into
`__TEXT`. That is a **dev/test profile optimization only**. It does not
close a production one-binary or signed/notarized-release cold-start gate.
Release still bakes the product models. `ci-test-assets` stays debug+CI
only. Signed/notarized release first-exec remains OPEN until measured.
Workspace `[profile.dev.package.sha2] opt-level = 3` speeds debug SHA-256
of the GGUF in `build.rs` (the `sha2` crate only). It is not a blanket
`build-override` (that would rebuild every proc-macro/build script at
opt-level 3). Other debug crates and release profiles are unchanged.
Digest verification is not skipped.

`setExtraHTTPHeaders` extra-header matrix passed `extra_http_headers_are_sent_on_goto`
(1/1, 53.66s) with extras on the wire for HTTP and HTTPS document, `/sub.js`
subresources, 302 `/jump` → `/landed`, and isolation (`tagged=false` on a
sibling context). Engine path is vendored `WebResourceLoad::continue_with_headers`
in `main_fetch` above TLS; PolicyProxy is pin/deny only. `spin_until` pumps the
Servo event loop so Continue loads can leave `LoadStatus::Started`. Goto no
longer sleeps 20ms after `Complete`; scripts are waited by `waitForFunction`.
`Deno.core.print` is not a controller logging channel (it is the engine IPC
stdout). Product label stays experimental web-runtime spike.

`Route.continue({ headers })` passed `route_continue_sends_extra_headers_on_http_and_https`
(1/1, 24.00s) with TLS `/continued` and `/sub.js` tagged. `url` / `method` /
`postData` stay fail-closed. The JS handler still runs at `page.route()`
registration and stores a static `RouteRule` (not per-request Playwright
callbacks).

`one_thousand_session_create_close_cycles` passed (1/1, 28.03s). Session ids
include a monotonic sequence so two creates in the same nanosecond cannot
collide. `web.session.close` publishes the session snapshot after remove.

Local runtime gates re-run after those fixes (exact, `--test-threads=1`):
`idle_supervisor_workers_are_not_cpu_hot` 20.89s, `idle_sessions_are_reaped`
19.29s, `worker_sandbox_denies_host_secret_paths` 23.64s,
`content_worker_crash_is_recovered_without_hanging` 17.50s,
`compatibility-inventory` 3/3 in 0.16s, `process-boundary` 7/7 in 29.79s,
`observe_read_search_research_screenshot_and_policy` 32.30s,
`twenty_independent_playwright_scripts` 186.39s (20 **repo fixtures**, not
the DoD's 20 independent third-party Playwright scripts).
`one_thousand_session_create_run_close_cycles` is active and passes in the
single-threaded session-daemon suite: 1000 create+run+close cycles complete
without the former harness abort or mozalloc SIGSEGV. The product 10s
`web.run` deadline is unchanged; the leak harness uses a 45-minute watchdog
so the full lifecycle gate can complete.

`web_doctor_json_does_not_spawn_runtime` 1/1 in 9.66s (bound 30s). The test
now isolates `GREPPY_STORE_DIR` so a skip-GC miss cannot scan the real
store. Doctor remains facts-only and does not spawn workers.

External blockers (codesign/notary, Windows-Linux CI, 8h soak, SBOM signatures,
human security review, 20 independent third-party Playwright scripts, size/RSS
vs Playwright+Chromium, macOS fexecve, `web-engine-servo` crate split) stay
unchecked.

### Interactive agent TUI (0.3.4)

`greppy agent` is a production interactive TUI on the same isolated
CoW/native worktree, sandbox, and `refs/greppy/agent/<run-id>` proposal as
`greppy -p`. The terminal event loop stays on the main thread; model
streaming and tools run on a worker. Token and thinking deltas are coalesced
through a capped buffer so a slow renderer cannot grow memory without bound.
Conversation history is preserved across prompts without cloning it on every
streamed token.

The surface is a one-line header (agent, repository, branch/worktree, model,
sandbox), a Markdown transcript with tool rows and collapsed thinking, a
grapheme-aware multiline composer, and a status footer with activity, tokens,
turns, and queued follow-ups. Submissions while the agent is busy become
visible queued follow-ups. Enter submits; Shift+Enter / Alt+Enter insert a
newline when the terminal reports those modifiers. PageUp/PageDown scroll by
the viewport. Follow-tail is automatic only at the bottom; End or a new
prompt restores it.

Slash commands: `/help`, `/clear` (confirms before discarding visible
context), `/model`, `/usage`, `/tools`, `/copy` (OSC 52 with a fallback
message), `/sessions`, `/name TITLE`, `/compact`, `/exit` `/quit` `/q`.
Ctrl+C cancels at a safe tool boundary and never interrupts an in-flight
edit; a second Ctrl+C exits after RAII terminal restoration (raw mode,
alternate screen, mouse, bracketed paste, cursor, title). Non-TTY stdin or
stdout refuse full-screen mode without emitting control sequences. `NO_COLOR`
and an ASCII fallback are honoured. Below 60×18 the UI shows a stable
"terminal too small" view and recovers on resize.

Sessions persist as versioned append-only JSONL under the Greppy data root
(`agent-sessions/<project>/`). `--continue` restores the latest project
session; `--resume SESSION_ID` restores a named one. A truncated tail
recovers the valid prefix. Persistence failure warns and keeps the in-memory
conversation. `/compact` retains recent messages plus an extractive summary.
Secrets and authorization headers are redacted from display and disk.

`--apply`, `--diff`, `--keep-worktree`, `--fresh`, `--workspace-backend`,
`--no-sandbox`, `--skip-selfcheck`, deadline, and token/turn limits remain
valid in interactive mode. `greppy -p` stdout/stderr/exit-code, sandbox,
workspace, proposal-ref, and apply behaviour are unchanged; `greppy -e -p`
still reaches grep passthrough.

The agent loop honours a cooperative cancel flag at the same safe boundaries
as the wall-clock deadline (between turns, after a stream, after a tool
returns) and exposes `LoopStop::Cancelled`.

## [0.3.3] — 2026-08-25

### Filesystem-CoW agent workspaces

`greppy -p` can create exact private Filesystem-CoW workspaces through the
purpose-specific `greppy-rift-core` hard fork. `--workspace-backend auto` is
the default: it attempts only O(1)-metadata CoW before model startup and falls
back to the unchanged 0.3.2 native Git-worktree path when the platform,
filesystem, or snapshot setup is unavailable. `native` forces the 0.3.2 path;
`cow` requires exact CoW, including per-file reflink trees, and fails explicitly
instead of silently copying.

Every CoW run replaces the linked-worktree control file with a real private Git
directory. Existing repository objects are exposed read-only through Git
alternates; new objects, indexes, refs, and model-created commits stay private
until `finish` exports one verified proposal commit. Main-checkout HEAD and
index remain unchanged. Identity and containment checks preserve a workspace
on suspected tampering instead of deleting or publishing it.

The retained snapshot core is a hard, purpose-specific MIT-licensed fork of
`anomalyco/rift`, pinned to an immutable revision. It contains only APFS,
Btrfs, and Linux reflink mechanics plus capability probing and cleanup. The
former Rift CLI, registry, hooks, FFI, workspace policy, and compatibility
surface are not part of Greppy.

Capability reporting distinguishes Btrfs subvolume snapshots from namespace-
walking CoW trees. APFS directory `clonefile` and Linux per-file `FICLONE`
remain exact explicit-preview backends, but `auto` does not select them because
both traverse repository metadata; Windows continues to use the native
fallback.

Btrfs templates are created and sealed read-only through the retained native
API. A warm snapshot may bypass the repeated full-tree cleanliness traversal
only when capability probing confirms both constant-time metadata and the
filesystem-enforced immutable source; other backends retain validation.
The registered 300,000-file Btrfs CI fixture measures ten warm creations and
fails above 500 ms median or 1,000 ms P95; the current candidate measured
345.735 ms median and 385.708 ms P95.

Windows agent workspaces and sandbox Cargo paths now resolve from native
`LOCALAPPDATA`/`USERPROFILE` roots instead of falling through a Unix-only
`HOME` assumption to a mixed `/.cache\\...` path. The Windows CI executes the
agent workspace suite so this native-fallback contract cannot regress silently.
Canonical extended-length paths are converted to ordinary drive/UNC syntax
only at the Git subprocess boundary because Git for Windows rejects `\\?\...`
values passed through `--git-dir`.

## [0.3.2] — 2026-08-24

### Parallel Agent Store CoW

Concurrent `greppy -p` runs now share one content-identified, immutable Base
Store for unchanged code while keeping a writable Delta Store private to each
agent. The Base identity covers the Git tree, store schema, indexer/extractor
contract, and summary and embedding contracts. One leased builder publishes a
complete graph, text index, summaries, and embeddings atomically; followers
reuse it read-only. Corrupt or incompatible generations are quarantined and
rebuilt, with an explicit full-private fallback if preparation cannot complete.

Overlay queries cover graph navigation, callers/callees, traversals, path and
impact, symbol and content search, FTS and vector search, `brief`, `read`,
`expand`, stats, freshness, and diagnostics. Dirty and deleted Base paths are
suppressed against the pinned Base commit, cross-layer edges resolve through
logical symbol identity, rankings merge deterministically, and an exact revert
removes the Delta contribution. Atomic Delta snapshots preserve the previous
generation across a failed publication.

`greppy index --agent-worktree` now builds or validates the same shared Base
the integrated agent will consume. `greppy -p --private-store` opts one run out
of Base reuse for diagnosis. `doctor`, `diagnostics`, and index-health output
report Store mode, identities, completeness, changed paths, cache hits, and
fallback reason. Shared Agent Bases participate in ownership-checked TTL/LRU
cache management and are protected from eviction by live reader leases.

The sandbox exposes the Base only as readable data and gives each agent an
isolated writable Delta. Differential full-reindex tests cover edits, deletes,
renames, untracked files, exact revert, graph and text query families, and
pre-publication crashes; concurrency tests gate ten agents and stress fifty
isolated Deltas. Base summaries and embeddings are reused across ten agents
without duplicate private rows.

### Batched brief

`brief` now accepts multiple symbols, including newline-delimited selectors on
stdin. Human and JSON output preserve requested order, apply the global output
budget only at whole-result boundaries, and return a usable retry when the next
complete result does not fit.

### Release hardening

The agent-efficiency diagnostic now removes each arm's fixed prompt from later-turn
input and treats provider errors as invalid coverage rather than product-cost
measurements. Isolated invalid arms receive bounded serial recovery after the
parallel run; remaining invalid sessions fail closed without weakening any
efficiency or quality threshold.

The integrated-agent navigation contract now treats one semantic `search`
result as a ranked answer-candidate set and forbids paraphrased semantic retry
loops. Exact-candidate evidence showed the requested definition at rank two on
the first call while an unconstrained agent repeated 50-plus equivalent
queries. The diagnostic corpus and its 20-percent efficiency thresholds remain
unchanged.

Explicit and scheduled CI soaks now build Linux debug binaries with the real
`cpu-only` feature, while macOS keeps its default Metal build. The previous
unqualified Linux soak correctly tripped Greppy's hard no-GPU-backend guard
before the battle suite could start.

The coding-outcome diagnostic now partitions its registered 41 tasks and
three arms into six deterministic runner shards, with at most three shards
active concurrently. A serial candidate completed 47 of 123 arms before the
six-hour timeout; three threads on one runner reached only 75 because local
build and toolchain contention erased much of the gain. Shards retain atomic
checkpoints and deterministic within-task arm order, and a separate fail-closed
merge requires six disjoint, complete task partitions before grading all 123
results once. Tasks, models, prompts, grading, and release thresholds are
unchanged.

Coding shards now treat each registered Pi timeout as a symmetric compute
cutoff rather than an infrastructure failure. After at least one completed turn,
the exact worktree snapshot at the cutoff is independently tested: a passing
snapshot is correct, a failing snapshot is an ordinary measured loss, all cost
remains charged, and no timeout replay occurs. Zero-turn cutoffs and
provider-reported errors remain invalid. This replaces the harness-v3
fresh-session recovery after exact-candidate evidence showed that complete
replays can hit the same task budget and merely double cost without resolving
the measurement. The manifest now also freezes
the Greppy-edit prompt hashes and describes the actual provider-dollar and
post-edit re-read thresholds instead of stale token-ratio wording. The binding
edit contract now matches the tested harness: all three arms receive the same
explicit `bash,read,edit,write` palette, and treatment rather than a hidden tool
restriction defines the Greppy-edit contrast.

That edit treatment now fails closed when a changed worktree has no observed
Greppy edit or Pi's built-in edit/write controls were used. Unified diffs
streamed to `greppy patch` on stdin contribute their touched files to the
post-edit re-read metric, and the prompt names the accepted unified-diff form
instead of leaving agents to retry incompatible patch marker formats.

Coding mutation preflight now accepts Pytest's completed quiet-mode progress
line as framework-proven failure evidence when it contains an `F` or `E` marker.
Pytest `-q` can omit the collection banner even though tests executed; this
previously invalidated a real two-test failure as infrastructure. Bare failure
text and all-passing progress remain fail-closed.

The packaged-daemon SIGKILL recovery smoke now creates a cold replacement
owner and proves an active model load before killing it. Polling for the
microsecond-scale active window of three warm embeddings produced a false
failure on fast macOS runners even though stale-socket recovery, concurrency,
and inference had already passed.

`read-file` accepts explicitly absolute diagnostic and artifact paths outside
the repository, while relative `../` traversal remains confined to the repo.
This lets integrated agents inspect downloaded gate artifacts without leaving
Greppy's read/navigation workflow.

Automatic CLI option recovery now treats POSIX `--` as a hard boundary. A
malformed invocation with option-looking positional arguments after the
terminator is refused once with bounded usage output instead of recursively
rewriting the same arguments until stack overflow.

Release-package acceptance now seeds unmanaged 0.3.1-shaped model and workspace
cache namespaces before indexing, proves `index` followed by `where-am-i`, and
then verifies that cache clearing removes managed data while preserving those
unmanaged legacy files. This covers upgrades from an existing cache as well as
the already-gated fresh-store package path.

## [0.3.0] — 2026-08-12

The first release of the 0.3 line, and it ships the whole line: everything
below, developed as 0.3.0 and 0.3.1, lands here together. (An interim
internal tag named v0.3.1 existed briefly during stabilisation and was
retired.)

### Fixes landed during bench stabilisation (2026-08-08 … 2026-08-12)

`index --agent-worktree` warms the store the agent actually reads: `greppy
-p` runs against an isolated data root beside the worktree, and the warm-up
now writes there instead of the operator's root — before this, prewarmed
agents still paid the full first index inside the measured run (9× slower,
confirmed end-to-end by the benchmark).

One invalid provider record degrades the record, not the file. Template-heavy
C++ headers (ClickHouse) lost hundreds of definitions to a single anonymous
node produced by grammar error-recovery; `.h` files whose C parse shows C++
syntax are re-extracted with the C++ grammar, and the skip detail now names
the violated contract rule.

A dead embedding-daemon endpoint degrades to in-process embedding instead of
failing every semantic query. `Failed` stays reserved for a live daemon that
actually holds the model; the error texts name a next action.

Edit receipts echo the landed span (±3 context lines, read back from disk,
changed lines marked). `who-calls` on a module names the module's own
definitions and the two commands that answer the question as meant.

### Answers that say what to do next

An answer about a stale index used to open with a freshness digest comparison
and never say what would fix it. The remediation now leads, phrased the way
`doctor` phrases it, and the digests follow as evidence. Index contention no
longer just reports that another indexer is "running" — it names the wait and
`greppy index status --json`, so the two messages stop forming a loop with no
exit.

`greppy search-pattern … --fixed` now names the flag when the flag is what
caused the miss: a pattern written as a regular expression cannot match under
`--fixed`, and the previous suggestions (look it up as a definition name,
reindex) led away from the cause.

### `index [PATH] [--agent-worktree]`

`--agent-worktree` prepares and indexes the worktree `greppy -p` runs in.
That worktree has its own workspace identity, so indexing the checkout left
the agent cold and it paid for the first index — graph and embeddings — inside
its own run.

### Corrections to the grep contract

`greppy PATTERN [FILE]` stays grep even when PATTERN happens to sit within two
edits of a command name: `greppy greppy FILE` was refused where real grep
printed the matching line. A mistyped subcommand carries no file operand, and
that is now what tells a typo from a pattern.

A mistyped flag is corrected rather than silently dropped — dropping `--jsoon`
handed text to a caller who asked for JSON.


`--deadline-secs N` / `GREPPY_DEADLINE_SECS` stops the agent loop cleanly between turns at a wall-clock budget and still delivers the proposal (or clean) outcome.

### `greppy -p` — a built-in coding agent

`greppy -p "TASK" [--model M]` runs a one-shot coding agent over the current
repository. The harness is greppy itself: a ~60-line static system prompt,
one tool — `greppy` (search/navigate/read/edit, plus commands via
`bash-smart -- CMD` so output arrives compacted) — and an agent loop ported
from pi v0.80.2 (MIT; see THIRD_PARTY.md and licenses/PI-LICENSE.txt).

Every run works in a per-repository agent worktree under the platform cache.
Tracked content is reset to HEAD before every run; ignored build caches are
kept deliberately so repeat runs stay fast (`--fresh` drops them too). Nested
repositories are removed; repositories with submodules are refused (the agent
worktree cannot reset them safely). The worktree's own greppy index is built on
first use and kept warm afterwards. The run ends as exactly one commit on
`refs/greppy/agent/<run_id>`, built from the base tree regardless of what
happened to HEAD in the worktree — nothing is edited in place. `git show <ref>`
reviews it, `git cherry-pick -n <ref>` applies it; `--apply` does so directly
but refuses a checkout with uncommitted changes. Concurrent `-p` runs fall
back to a disposable temp worktree when the stable tree is locked. Host-side
git against the worktree pins the linked git directory recorded at creation; a
rewritten worktree `.git` aborts the run (`Tampered`) rather than redirecting
into the user checkout.

Inference is localhost-only (plain HTTP, no TLS stack in the client): an
Anthropic-Messages-compatible gateway (standard: CLIProxyAPI on
127.0.0.1:8317; `GREPPY_ENDPOINT`, `GREPPY_MODEL`, `GREPPY_API_KEY`) with
strict SSE validation, transient-failure retry, and stream caps. No provider
SDKs, no stored credentials. Tool subprocesses are write-confined to the run
worktree, a per-run scratch dir (`TMPDIR`), an isolated greppy data root for
that worktree (store + lock namespace; not the operator's global greppy data),
and `~/.cargo/{registry,git}` only — never the platform cache wholesale, the
global temp root, or `~/.cargo/bin` / credentials (Seatbelt on macOS, Landlock
on Linux; `--no-sandbox` / `GREPPY_NO_SANDBOX=1` disables). Store GC is skipped
under `GREPPY_AGENT_RUN`. Reads and network stay open — network confinement
remains future work. Credential env vars are stripped from tool children and
agent runs refuse to nest (`GREPPY_AGENT_RUN`).

`AGENTS.md` gains an `AGENT:` section documenting `-p` as a delegation
primitive for host agents; the frozen-prompt hash moved with that approved
change.

### The 0.3.0 development line

A breaking release: greppy stops being a navigator that hands you file paths
and becomes the whole loop — find the symbol, read exactly it, change exactly
what you read, and get a receipt instead of re-reading. No aliases, no legacy
paths, no deprecation period: vocabulary that is gone is refused, not quietly
translated.

### The surface is the contract

`AGENTS.md` IS the system prompt, and twelve guard tests hold it: eleven pin
the concepts (which verbs exist per section, the result-line shape, that a
footer flag holds for every command in its section, that retired vocabulary
never returns), and one freezes the file byte for byte — changing it requires
updating an approved hash, which is a deliberate signature rather than an
accident. A separate 33-case release smoke gate ran every advertised line
against the built binary, so the manual could not promise what the code did
not do.

### Search — one family on one axis

`search "WHAT IT DOES"` (meaning), `search-symbol NAME` (name),
`search-pattern REGEX [--fixed]` (text). A miss cascades through case and
underscore variants, edit distance, word overlap and finally meaning, showing
only the best tier and labelling its confidence. Counts always describe the
set that was printed.

### Navigate

`where-am-i` opens a session: languages, file and definition census with
documentation and configuration counted separately, each module with its most
referenced symbols, entry points and test roots — each level a screen with a
true count and an expand id for the rest. `who-calls` and `callees` answer for
several symbols at once, grouped, in the single-symbol row shape
(`file:line  name`, tests marked). `brief` sketches a body — signature plus
one line per step naming the symbol used there — instead of bundling three
commands. `impact` is a tree of what a change reaches, each row with what it
does, obeying the same size law as everything else. `path --from A --to B`
prints the call chains as a tree of the call sites they hang on.
`find-usages` is gone; who-calls walks CALLS and USAGE, which is what it
promised.

### Read

`read S` returns the definition byte-exactly, `read-smart S` folds nested
blocks below `--depth` into one-line semantic descriptions, `read-file PATH`
paginates at 400 lines. `--handle` names exactly the span that was printed —
including when the output was cut — and `replace-span` takes it.

### Edit — eleven verbs, receipts that never lie

`replace`, `replace-text`, `replace-lines`, `replace-span`, `insert-lines`,
`delete`, `delete-lines`, `patch`, `write`, `rename`, `undo`. `NEW`/`DIFF`
come from stdin when absent. A receipt names every span that was touched
(`applied f.txt:1,3  4e689e`); `--dry-run` says "would apply" and changes
nothing; a refusal states its reason with evidence (`OLD occurs 2 times —
nothing written`) instead of guessing, and `undo` refuses when a later edit
touched the same span. `patch` lands whole or not at all.

### Everywhere

`--path`, `--json`, `--limit`/`--offset`, `--root` and `--help` hold for every
command. Empty answers exit 0 and say so; unanswerable questions exit non-zero
and say why; the search family keeps grep's codes and the grep-compatible form
stays byte-identical. The byte budget (`--max-bytes`) works again after the
module split had silently disabled it, and it never shrinks an answer to zero
rows with a retry that would loop.

### Build

GPU acceleration is the default: Metal on macOS, CUDA on Linux and Windows,
enforced at compile time; `--features cpu-only` is the single escape. `lib.rs`
went from 26k lines to 10.5k across thirteen modules.

### Not in this release

`bash-smart` is compiled out (`--features bash-smart` for development): the
training-free layers exist and are tested, but the classifier head that makes
them smart is 0.4.0 work, and the release does not ship a name that promises
more than it delivers. Known and deferred: ~13% of CALLS edges resolve on
ambiguous names, group imports extract only their first name, and the retired
git-scope search machinery is still present as dead code.


## [0.2.1] — 2026-07-20

First gate-qualified release: cut only after CI, CodeQL, the dependency
security audit, the task-bank reproducibility audit, the navigation-regime
agent benchmark, and the summary-quality gate passed on the release commit,
then signed, notarized, and attested (SBOM + provenance). Ships the complete
four-model MSCC evidence (MiniMax-M3, GLM-5.2, Qwen3.6-27B, Kimi-K3) and the
accompanying paper.

### Added

- Embedded Qwen3.5-0.8B Q4_K_M/MTP purpose summaries for `brief` and
  `semantic-search`, with CPU, Metal, and CUDA inference.
- Versioned JSON contracts with exact spans, source signatures, summaries, and
  durable expand handles.
- Shared inference backend registry, device probing, memory checks, daemon
  status, and model digests in `greppy doctor --json`.
- Managed cache inspection, garbage collection, and explicit clearing.
- Windows named-pipe transport for the embedded inference daemons.

### Changed

- Ordinary grep invocations are byte-exact real-`grep` passthrough and have no
  index, model, or cache side effects.
- Freshness is fail-closed: Greppy does not knowingly print stale source
  evidence.
- EmbeddingGemma and Qwen model assets are mandatory product assets in every
  binary; only the inference backend/device is selectable.
- Model idle TTL is 300 seconds and daemon process idle TTL is 1800 seconds.

### Fixed

- `greppy index` publishes the complete graph snapshot when embedding
  inference degrades (model load failure or failed batches) instead of
  discarding all indexing work with `EXIT_IO`; the vectors that did embed are
  kept and the next semantic query resumes the remainder in the background.

### Removed

- Synthetic grep-output augmentation, sidecars, and
  `NON_CANONICAL_CODE_HINT`.
- The `--vectors` switch and public model-disable/model-path controls.
- Installation or packaging under the binary name `grep`.
- The in-product self-updater.

### Licensing and hosting

- Source relicensed MIT → Apache-2.0 (embedded model terms unchanged:
  EmbeddingGemma under the Gemma Terms, the in-house Qwen3.5 fine-tune under
  Apache-2.0).
- Model weights hosted as public, ungated Hugging Face repos
  (`metricspace/embeddinggemma-300m-q4k`, `metricspace/greppy-qwen35-mtp-q4km`);
  the build fetches and SHA-256-verifies them before embedding.

## [0.1.2]

- Last pre-`v0.2.0` development release.
