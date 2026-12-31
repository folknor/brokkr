#!/usr/bin/env node
"use strict";

// Offline smoke test for prepare.js. Exercises corpus-fidelity
// behaviors against a generated
// fixture: author-attr preservation, data-URI normalization, font-family
// rewriting, inline-run whitespace, and the img background-color hack
// removal. Run: node scripts/litehtml-prepare/smoke.js. Exits non-zero on failure
// and keeps the failed run's files under the repository's .brokkr/ scratch
// directory for inspection; cleans up on success. Nothing is written to the
// system temporary directory.
// The smoke itself is offline and does not launch Chrome, but it needs the
// package's pnpm-managed modules. Litehtml commands provision those lazily, and
// a fresh install may download them and Puppeteer's browser. Keep that optional
// setup out of every `brokkr check`.

const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const { execFileSync } = require("child_process");

const postcss = require("postcss");
const cheerio = require("cheerio");
const { PNG } = require("pngjs");
const { imageSize } = require("image-size");

const scratchRoot = path.join(__dirname, "..", "..", ".brokkr", "litehtml-smoke");
fs.mkdirSync(scratchRoot, { recursive: true });
const tmpDir = fs.mkdtempSync(path.join(scratchRoot, "run-"));

function pngDataUri(width, height, rgb) {
	const png = new PNG({ width, height });
	for (let i = 0; i < width * height; i++) {
		png.data[i * 4] = rgb[0];
		png.data[i * 4 + 1] = rgb[1];
		png.data[i * 4 + 2] = rgb[2];
		png.data[i * 4 + 3] = 0xff;
	}
	const buf = PNG.sync.write(png, { colorType: 2 });
	return `data:image/png;base64,${buf.toString("base64")}`;
}

const redUri = pngDataUri(40, 30, [0xff, 0, 0]);
const tallUri = pngDataUri(1, 16385, [0xff, 0, 0]);
const longRun = `<span>${"a".repeat(60)}</span><span>${"b".repeat(60)}</span>`;
const pngPrefix = "data:image/png;base64,";
const redBytes = Buffer.from(redUri.slice(pngPrefix.length), "base64");
const missingIend = pngPrefix + redBytes.subarray(0, -12).toString("base64");
const duplicateIhdr = pngPrefix + Buffer.concat([
	redBytes.subarray(0, 33), redBytes.subarray(8, 33), redBytes.subarray(33),
]).toString("base64");
// Both 4x4 PNGs have valid chunk CRCs and IEND. One lacks the zlib checksum;
// the other inflates to 145 bytes, beyond the 4x4 validation limit of 144.
const missingChecksum = pngPrefix +
	"iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAACElEQVR4nGNgoBwAAPaQgkIAAAAASUVORK5CYII=";
const excessPixels = pngPrefix +
	"iVBORw0KGgoAAAANSUhEUgAAAAQAAAAECAYAAACp8Z5+AAAADElEQVR4nGNgGGQAAACRAAGGNex4AAAAAElFTkSuQmCC";
const rawScript = "\n  const message = `first  \n\n    second`;\n\t";
const rawStyle = '\n  .literal::after {\n    content: " keep  ";  \n\n  }\n  ';
const cacheOrigin = "http://prepare-smoke.invalid/";
const cacheUrl = new URL("cached.png", cacheOrigin).href;
const brokenCacheUrl = new URL("broken.png", cacheOrigin).href;
const linkedCacheUrl = new URL("linked.png", cacheOrigin).href;

const input = `<!DOCTYPE html>
<html>
<head>
<style>
@font-face { font-family: 'BrandFont'; src: url('data:font/woff2;base64,AAAA'); }
body { font-family: Arial, sans-serif !important; }
p { font-family: Georgia; }
.bigimg { background-color: red; }
.desktop img { background-color: blue; }
img { background-color: #d0d0d0; }
</style>
<style id="raw-style">${rawStyle}</style>
<style id="blank-style"> \n\t </style>
</head>
<body>
<img id="only-set" srcset="https://example.org/banner.png 1x">
<img id="relative" src="local.png" srcset="https://example.org/banner.png 2x">
<img id="upper" src="  ${cacheUrl.replace("http:", "HTTP:")} ">
<style id="layers">
@media screen { .x::before {
	content: "font-family: Literal";
	--font-family: original;
	background: url(data:image/png;base64,AAAA), red image-set("remote.png" 1x) center/cover !important;
	font-family: Serif ! important;
	background-image: linear-gradient(red,blue), image-set(url("https://example.org/a).png") 1x);
} }
</style>
<style id="commented"><!--
.b { background: blue url("b;.png") no-repeat; }
.o { font-family: Verdana; background-image: url(https://example.org/o.png); }
img { background-color: #c0c0c0; }
--></style>
<div style="display:none; stray"><section id="stray-hidden"></section></div>
<div id="short" style="BACKGROUND:#fff url(remote.png) no-repeat"></div>
<div id="quoted" style='background-image:url("https://example.org/a).png"); color:red'></div>
<div style="max-height:0.9em; overflow:hidden"><section id="fraction"></section></div>
<div style="--display:none"><section id="custom"></section></div>
<div style="max-height:0px; overflow:hidden"><section id="pruned"></section></div>
<img id="author-width" src="${redUri}" width="20">
<img id="natural" src="${redUri}">
<img id="cache-hit" src="${cacheUrl}">
<img id="broken-cache" src="${brokenCacheUrl}">
<img id="linked-cache" src="${linkedCacheUrl}">
<img id="missing-iend" src="${missingIend}" width="24" height="12">
<img id="duplicate-ihdr" src="${duplicateIhdr}">
<img id="missing-checksum" src="${missingChecksum}">
<img id="excess-pixels" src="${excessPixels}">
<img id="oversized-attrs" src="${missingIend}" width="4097" height="1024">
<img id="oversized-style" src="${missingIend}" style="width:1024px;height:4097px">
<img id="oversized-ratio" src="${missingIend}" width="3000">
<img id="oversized-edge" src="${missingIend}" width="1" height="16385">
<img id="oversized-natural" src="${tallUri}">
<div id="oversized-svg"><svg viewBox="0 0 4097 1024"></svg></div>
<div id="raw-fragment"><p id="joined"><span>A</span><!--marker--><span>B</span></p><script id="raw-script">${rawScript}</script></div>
<table><tr>
<td background="https://cdn.example.com/banner.jpg">points banner</td>
<td background="data:image/png;base64,AAAA">stable banner</td>
<td style="font-family:Courier">styled</td>
</tr></table>
<p>${longRun}</p>
<div><b>x</b> <i>y</i><div>block</div></div>
<div><font color="red">f</font><span>s</span><div>block2</div></div>
</body>
</html>
`;

const inputPath = path.join(tmpDir, "input.html");
const outputPath = path.join(tmpDir, "output.html");
const extractPath = path.join(tmpDir, "extract.html");
const fontPath = path.join(tmpDir, "ahem.ttf");
const cacheDir = path.join(tmpDir, "cache");
fs.writeFileSync(inputPath, input);
// injectAhemFont only base64s the bytes; content is irrelevant here.
fs.writeFileSync(fontPath, Buffer.from("not a real font"));
fs.mkdirSync(cacheDir);
function cacheFile(url) {
	return path.join(cacheDir, crypto.createHash("sha256").update(url).digest("hex"));
}
const cachePath = cacheFile(cacheUrl);
const brokenCachePath = cacheFile(brokenCacheUrl);
const orphan = `${cachePath}.${"a".repeat(16)}.part`;
const unrelated = path.join(cacheDir, "other.part");
fs.writeFileSync(cachePath, redBytes);
fs.writeFileSync(brokenCachePath, redBytes.subarray(0, -12));
fs.writeFileSync(orphan, "unfinished");
fs.writeFileSync(unrelated, "outside the cache naming scheme");
// A linked entry is a miss: never read through, its target never touched.
const linkTarget = path.join(tmpDir, "link-target.png");
const linkedCachePath = cacheFile(linkedCacheUrl);
fs.writeFileSync(linkTarget, redBytes);
const linkTargetTime = new Date(0);
fs.utimesSync(linkTarget, linkTargetTime, linkTargetTime);
fs.symlinkSync(linkTarget, linkedCachePath);

// The broken cache entry triggers a refetch. Let prepare parse the URL, then
// fail at the HTTP client without a DNS lookup or a socket.
const offlinePrepare = `
function refuseFetch() {
	throw new Error("network unavailable in prepare smoke fixture");
}
require("node:http").get = refuseFetch;
require("node:https").get = refuseFetch;
require(process.argv[1]);
`;
execFileSync(
	process.execPath,
	[
		"-e",
		offlinePrepare,
		"--",
		path.join(__dirname, "prepare.js"),
		"prepare",
		inputPath,
		outputPath,
		"--cache-dir",
		cacheDir,
		"--ahem-font",
		fontPath,
		"--fallback-aspect-ratio",
		"2.0",
	],
	{ stdio: ["ignore", "inherit", "inherit"] },
);

const out = fs.readFileSync(outputPath, "utf-8");
const $ = cheerio.load(out);
execFileSync(process.execPath, [
	path.join(__dirname, "prepare.js"),
	"extract",
	outputPath,
	extractPath,
	"--selector",
	"#raw-fragment",
]);
const extracted = fs.readFileSync(extractPath, "utf-8");

let failures = 0;
function check(name, ok) {
	if (ok) {
		process.stdout.write(`ok   ${name}\n`);
	} else {
		failures++;
		process.stdout.write(`FAIL ${name}\n`);
	}
}

function hasPlaceholderSize(selector, width, height) {
	const src = $(selector).attr("src");
	if (!src?.startsWith(pngPrefix)) return false;
	const size = imageSize(Buffer.from(src.slice(pngPrefix.length), "base64"));
	return size.width === width && size.height === height;
}

function rejectsUnknownOption(args, command) {
	try {
		execFileSync(
			process.execPath,
			[path.join(__dirname, "prepare.js"), ...args],
			{ encoding: "utf-8" },
		);
		return false;
	} catch (error) {
		return (
			error.status === 1 &&
			String(error.stderr).includes(command + ": unknown option '--unknown'")
		);
	}
}

check(
	"unknown prepare options are rejected",
	rejectsUnknownOption(["prepare", inputPath, outputPath, "--unknown"], "prepare"),
);
check(
	"unknown extract options are rejected",
	rejectsUnknownOption(["extract", inputPath, outputPath, "--unknown"], "extract"),
);
check(
	"unknown outline options are rejected",
	rejectsUnknownOption(["outline", inputPath, "--unknown"], "outline"),
);

// Item 11: data-URI images are re-encoded to gray placeholders of the
// same natural size.
check("data-URI src replaced", !out.includes(redUri));
check(
	"placeholders keep natural size 40x30",
	hasPlaceholderSize("#author-width", 40, 30) && hasPlaceholderSize("#natural", 40, 30),
);
check("valid cached PNG supplies dimensions", hasPlaceholderSize("#cache-hit", 40, 30));
check(
	"truncated cached PNG is discarded and falls back",
	!fs.existsSync(brokenCachePath) && hasPlaceholderSize("#broken-cache", 200, 100),
);
check(
	"linked cache entry is a miss and its target is untouched",
	hasPlaceholderSize("#linked-cache", 200, 100) &&
		fs.statSync(linkTarget).mtimeMs === 0 &&
		fs.lstatSync(linkedCachePath).isSymbolicLink(),
);
check("interrupted cache stage removed", !fs.existsSync(orphan));
check(
	"unrelated part file preserved",
	fs.readFileSync(unrelated, "utf-8") === "outside the cache naming scheme",
);
check("PNG without IEND uses author dimensions", hasPlaceholderSize("#missing-iend", 24, 12));
check("PNG with a duplicate IHDR uses fallback", hasPlaceholderSize("#duplicate-ihdr", 200, 100));
check("PNG with incomplete zlib stream uses fallback", hasPlaceholderSize("#missing-checksum", 200, 100));
check("PNG exceeding the inflate budget uses fallback", hasPlaceholderSize("#excess-pixels", 200, 100));
check(
	"oversized author dimensions use a bounded PNG",
	hasPlaceholderSize("#oversized-attrs", 200, 100) &&
		$("#oversized-attrs").attr("width") === "4097" &&
		$("#oversized-attrs").attr("height") === "1024",
);
check("oversized style dimensions use a bounded PNG", hasPlaceholderSize("#oversized-style", 200, 100));
check("oversized ratio-derived dimensions use a bounded PNG", hasPlaceholderSize("#oversized-ratio", 200, 100));
check("long narrow image uses a bounded PNG", hasPlaceholderSize("#oversized-edge", 200, 100));
check("oversized natural dimensions use fallback", hasPlaceholderSize("#oversized-natural", 200, 100));
check("oversized SVG viewBox uses a bounded PNG", hasPlaceholderSize("#oversized-svg img", 100, 100));

// Item 10: author width attr survives, no height invented next to it;
// the attr-less img gets both attrs from the natural size.
check("author width=20 preserved", /<img[^>]*width="20"(?![^>]*height=)/.test(out));
check("attr-less img gains 40x30", $("#natural").attr("width") === "40" && $("#natural").attr("height") === "30");

// Item 12: font-family declarations rewritten, importance preserved,
// author @font-face gone, ahem @font-face present.
check("author @font-face removed", !out.includes("BrandFont"));
check("ahem @font-face injected", out.includes("font-family: 'ahem';"));
check(
	"important font decl rewritten",
	out.includes("font-family: 'ahem' !important") && !out.includes("Arial"),
);
check("plain font decl rewritten", !out.includes("Georgia"));
check(
	"inline style font rewritten",
	// Only the value is replaced; the author's spacing around the colon stays.
	$('td:contains("styled")').attr("style") === "font-family:'ahem'",
);

check("responsive candidates removed", !$("img[srcset]").length);
check("relative fallback preserved", $("#relative").attr("src") === "local.png");
check("mixed case URL normalized", $("#upper").attr("src") === $("#cache-hit").attr("src"));
const declarations = new Map();
postcss.parse($("#layers").text()).walkDecls((decl) => {
	declarations.set(decl.prop, decl);
});
check("literal preserved", declarations.get("content")?.value === '"font-family: Literal"');
check("custom property preserved", declarations.get("--font-family")?.value === "original");
check("priority preserved", declarations.get("font-family")?.important &&
	declarations.get("font-family").value === "'ahem'");
check("nested external image stripped", declarations.get("background-image")?.value === "none");
check("shorthand keeps local layers, priority and geometry", declarations.get("background")?.important &&
	declarations.get("background").value === "url(data:image/png;base64,AAAA), red none center/cover");
check("inline shorthand keeps color", $("#short").attr("style") === "BACKGROUND:#fff none no-repeat");
const quoted = postcss.parse($("#quoted").attr("style")).nodes;
check("quoted parenthesis", quoted.length === 2 && quoted[0].value === "none" && quoted[1].value === "red");
const commented = $("#commented").text();
check("unparseable stylesheet still normalized", commented.includes("font-family: 'ahem'") &&
	commented.includes("background: blue none no-repeat") &&
	commented.includes("background-image: none") && !commented.includes("#c0c0c0") &&
	commented.trimEnd().endsWith("-->"));
const outline = execFileSync(process.execPath, [
	path.join(__dirname, "prepare.js"), "outline", inputPath, "--full", "--selectors",
], { encoding: "utf8" });
check("visible sections survive", outline.includes("section#fraction") && outline.includes("section#custom"));
check("zero height clipped", !outline.includes("section#pruned"));
check("hidden despite a stray word", !outline.includes("section#stray-hidden"));

// Item 13: long inline runs stay verbatim - adjacent spans must not gain
// a newline between them; the deliberate space between <b> and <i>
// survives in the mixed-content run.
check("long inline run verbatim", out.includes("</span><span>"));
check("inter-inline space survives", out.includes("</b> <i>"));
// Legacy inline tags (`<font>` and kin) join the inline run too: treated as
// blocks they were split onto their own line, inventing whitespace.
check("font stays in the inline run", out.includes("</font><span>"));
for (const [command, html] of [["prepare", out], ["extract", extracted]]) {
	const siblings = cheerio.load(html)("#joined").contents().toArray();
	check(`${command} keeps comment without intervening text`, siblings.length === 3 &&
		siblings[0].name === "span" && siblings[1].type === "comment" &&
		siblings[1].data === "marker" && siblings[2].name === "span");
	check(`${command} preserves multiline script text`, html.includes(`<script id="raw-script">${rawScript}</script>`));
	check(`${command} preserves multiline style text`, html.includes(`<style id="raw-style">${rawStyle}</style>`));
	check(`${command} preserves whitespace-only style text`, html.includes('<style id="blank-style"> \n\t </style>'));
}

// Legacy `background` attribute: remote URL stripped (Chrome would
// fetch it at capture time), data URI left alone.
check("remote background attr stripped", !out.includes("cdn.example.com/banner.jpg"));
check(
	"data-URI background attr survives",
	out.includes('background="data:image/png;base64,AAAA"'),
);

// Item 14: bare img background-color hack stripped, lookalikes intact.
check("bare img bg rule stripped", !out.includes("#d0d0d0"));
check(".bigimg rule survives", out.includes(".bigimg { background-color: red; }"));
check(".desktop img rule survives", out.includes(".desktop img { background-color: blue; }"));

if (failures > 0) {
	process.stdout.write(`\n${failures} failure(s); output kept at ${outputPath}\n`);
	process.exit(1);
}
fs.rmSync(tmpDir, { recursive: true, force: true });
process.stdout.write("\nsmoke: all checks passed\n");
