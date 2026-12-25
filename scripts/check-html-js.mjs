import fs from "node:fs";
import vm from "node:vm";

const files = [
  "src/ui.html",
  "src/home.html",
  "src/library.html",
  "src/settings.html",
];

let checked = 0;
for (const file of files) {
  const html = fs.readFileSync(file, "utf8");
  const blocks = [...html.matchAll(/<script\\b[^>]*>([\\s\\S]*?)<\\/script>/gi)];
  for (let index = 0; index < blocks.length; index += 1) {
    const source = blocks[index][1];
    if (!source.trim()) continue;
    new vm.Script(source, { filename: file + "#script-" + (index + 1) });
    checked += 1;
  }
}
if (checked === 0) {
  throw new Error("No embedded browser JavaScript blocks were found.");
}
console.log("Validated " + checked + " embedded JavaScript blocks across " + files.length + " HTML files.");
