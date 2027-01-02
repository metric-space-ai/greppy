import { chromium } from "playwright";

const browser = await chromium.launch();
const page = await browser.newPage();
await page.setContent(`<!DOCTYPE html><html><body>
<input id="f" type="file">
<script>
window.changed = 0;
window.inputed = 0;
document.getElementById("f").addEventListener("change", function() { window.changed += 1; });
document.getElementById("f").addEventListener("input", function() { window.inputed += 1; });
</script>
</body></html>`);
// DataTransfer must retain the File's timestamp, including times before 1970.
// This isolates metadata loss in the DOM from native path staging.
const transferTimes = await page.evaluate(() => [1600000000000, -1000].map(modified => {
  const file = new File(["contents"], "metadata.txt", {lastModified: modified});
  const transfer = new DataTransfer();
  transfer.items.add(file);
  return [transfer.items[0].getAsFile().lastModified, transfer.files[0].lastModified];
}));
if (transferTimes.length !== 2 || transferTimes[0][0] !== 1600000000000 ||
    transferTimes[0][1] !== 1600000000000 || transferTimes[1][0] !== -1000 ||
    transferTimes[1][1] !== -1000) {
  throw new Error("DataTransfer lost File.lastModified: " + JSON.stringify(transferTimes));
}
await page.setInputFiles("#f", ["FILE_PATH"]);
const result = await page.locator("#f").setInputFiles(["FILE_PATH"]);
const got = await page.evaluate(() => {
  const el = document.getElementById("f");
  return {
    count: el && el.files ? el.files.length : -1,
    name: el && el.files && el.files[0] ? el.files[0].name : "",
    modified: el && el.files && el.files[0] ? el.files[0].lastModified : null,
    changed: window.changed,
    inputed: window.inputed,
  };
});
if (got.count !== 1 || got.name !== "sample.txt" || got.modified !== 1600000000000 || got.changed !== 2 || got.inputed !== 2) {
  throw new Error(
    "DOM FileList/change not populated (Servo blocker): " +
      JSON.stringify({ result, got }),
  );
}
// A page that sends a file piece by piece gets each piece alone, however it reads it.
const pieces = () => page.evaluate(async () => {
  const file = document.getElementById("f").files[0];
  const piece = file.slice(2, 6);
  const text = async (blob) => (await fetch(URL.createObjectURL(blob))).text();
  const read = await new Promise((done) => {
    const reader = new FileReader();
    reader.onload = () => done(reader.result);
    reader.readAsText(piece);
  });
  return [
    await piece.text(), new TextDecoder().decode(await piece.arrayBuffer()), read, await text(piece),
    await text(file), await text(file.slice(4, 4)), piece.size, await file.text(),
  ].join("|");
});
const expected = "load|load|load|load|upload-bytes||4|upload-bytes";
const inMemory = await pieces();
if (inMemory !== expected) throw new Error("pieces of a file: " + inMemory);
// Chosen in the dialog of the browser, the file stays on the disk.
await page.locator("#f").click();
await page.waitForFunction(() => window.changed > 2);
const onDisk = await pieces();
if (onDisk !== expected) throw new Error("pieces of a file on the disk: " + onDisk);
await browser.close();
