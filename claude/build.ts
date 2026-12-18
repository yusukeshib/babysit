/**
 * Bundles the plugin's entry points into plain Node ESM under dist/ (run with
 * `bun build.ts`; `bun build.ts --check` fails when the committed dist/
 * differs from a fresh build). Nothing outside dist/ is needed at runtime
 * except `node`.
 */
import * as fs from "node:fs";
import * as path from "node:path";

const root = import.meta.dir;
const out = path.join(root, "dist");
const check = process.argv.includes("--check");
const target = check ? path.join(root, "..", "target", "claude-dist-check") : out;

fs.rmSync(target, { recursive: true, force: true });
const result = await Bun.build({
	entrypoints: ["mcp-server", "hook"].map((name) => path.join(root, "src", `${name}.ts`)),
	outdir: target,
	target: "node",
	format: "esm",
	naming: "[name].mjs",
	minify: false,
});
if (!result.success) {
	for (const log of result.logs) console.error(log);
	process.exit(1);
}
if (check) {
	let stale = false;
	const names = new Set([...fs.readdirSync(target), ...(fs.existsSync(out) ? fs.readdirSync(out) : [])]);
	for (const name of names) {
		const fresh = fs.existsSync(path.join(target, name)) ? fs.readFileSync(path.join(target, name), "utf8") : "";
		const committed = fs.existsSync(path.join(out, name)) ? fs.readFileSync(path.join(out, name), "utf8") : "";
		if (fresh !== committed) {
			console.error(`claude/dist/${name} is stale: run \`bun build.ts\` in claude/`);
			stale = true;
		}
	}
	process.exit(stale ? 1 : 0);
}
