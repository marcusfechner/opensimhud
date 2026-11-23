const fs = require("node:fs");
const path = require("node:path");

const root = path.resolve(__dirname, "..");
const read = (file) => fs.readFileSync(path.join(root, file), "utf8");
const failures = [];

function capture(text, pattern, label) {
  const match = text.match(pattern);
  if (!match) throw new Error(`Could not find ${label}`);
  return match[1];
}

function idsFrom(text, pattern) {
  return Array.from(text.matchAll(pattern), (match) => match[1]);
}

function compare(label, expected, actual) {
  const expectedSet = new Set(expected);
  const actualSet = new Set(actual);
  const missing = [...expectedSet].filter((id) => !actualSet.has(id));
  const extra = [...actualSet].filter((id) => !expectedSet.has(id));
  const duplicates = actual.filter((id, index) => actual.indexOf(id) !== index);
  if (missing.length || extra.length || duplicates.length) {
    failures.push(
      `${label}: ${[
        missing.length && `missing ${missing.join(", ")}`,
        extra.length && `extra ${extra.join(", ")}`,
        duplicates.length && `duplicate ${[...new Set(duplicates)].join(", ")}`,
      ]
        .filter(Boolean)
        .join("; ")}`
    );
  }
}

const productionCatalog = idsFrom(
  capture(read("app/src/shared/catalog.ts"), /export const CATALOG: CatalogEntry\[\] = \[([\s\S]*?)\n\];/, "production overlay catalog"),
  /\bid:\s*"([^"]+)"/g
);
const productionModules = fs
  .readdirSync(path.join(root, "app/src/overlay/overlays"), { withFileTypes: true })
  .filter((entry) => entry.isFile() && entry.name.endsWith(".ts") && entry.name !== "index.ts")
  .flatMap((entry) => idsFrom(read(`app/src/overlay/overlays/${entry.name}`), /HUD\.register\(\s*"([^"]+)"/g));
compare("Production overlay modules vs catalog", productionCatalog, productionModules);

const mockupCatalog = idsFrom(
  capture(read("mockups/app.js"), /const CATALOG = \[([\s\S]*?)\n  \];/, "settings mockup catalog"),
  /\bid:\s*"([^"]+)"/g
);
const gallery = capture(read("mockups/index.html"), /const OVERLAYS = \[([\s\S]*?)\n  \]\.map/, "gallery overlay list");
const galleryIds = Array.from(gallery.matchAll(/\[\s*"([^"]+)"\s*,\s*"[^"]+"\s*\]/g), (match) => match[1]);
compare("Settings mockup vs production catalog", productionCatalog, mockupCatalog);
compare("Gallery vs production catalog", productionCatalog, galleryIds);

const mockupDirectory = path.join(root, "mockups/overlays");
const mockupModules = fs
  .readdirSync(mockupDirectory, { withFileTypes: true })
  .filter((entry) => entry.isFile() && entry.name.endsWith(".js"))
  .flatMap((entry) => {
    const moduleIds = idsFrom(read(`mockups/overlays/${entry.name}`), /HUD\.register\(\s*"([^"]+)"/g);
    if (moduleIds.length !== 1 || moduleIds[0] !== path.basename(entry.name, ".js")) {
      failures.push(`${entry.name}: expected one HUD.register matching its filename`);
    }
    if (!fs.existsSync(path.join(mockupDirectory, `${path.basename(entry.name, ".js")}.css`))) {
      failures.push(`${entry.name}: missing matching CSS file`);
    }
    return moduleIds;
  });
compare("Mockup overlay modules vs production catalog", productionCatalog, mockupModules);

if (failures.length) {
  console.error("Mockup parity check failed:");
  for (const failure of failures) console.error(`- ${failure}`);
  process.exitCode = 1;
} else {
  console.log(`Mockup parity OK (${productionCatalog.length} overlays).`);
}
