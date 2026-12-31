#!/usr/bin/env node
"use strict";

const fs = require("fs");
const path = require("path");
const crypto = require("crypto");
const https = require("https");
const http = require("http");
const { Buffer } = require("buffer");
const { once } = require("events");
const { pipeline } = require("stream/promises");
const { inflateSync } = require("zlib");

const cheerio = require("cheerio");
// image-size 2.x exports a namespace, not a callable; `imageSize` is the
// buffer-only sizer (file-path input moved to image-size/fromFile).
const { imageSize: sizeOf } = require("image-size");
const { PNG } = require("pngjs");

// ---------------------------------------------------------------------------
// CLI argument parsing
// ---------------------------------------------------------------------------

function parseValueOptions(args, command, optionNames) {
	const opts = {};
	for (let i = 0; i < args.length; i += 2) {
		const key = args[i];
		if (!Object.prototype.hasOwnProperty.call(optionNames, key)) {
			throw new Error(command + ": unknown option '" + key + "'");
		}
		if (i + 1 >= args.length || args[i + 1] === "") {
			throw new Error(command + ": " + key + " requires a value");
		}
		const name = optionNames[key];
		if (Object.prototype.hasOwnProperty.call(opts, name)) {
			throw new Error(command + ": " + key + " was provided more than once");
		}
		opts[name] = args[i + 1];
	}
	return opts;
}

function parseArgs(argv) {
	const args = argv.slice(2);
	const command = args[0];

	if (command === "prepare") {
		const input = args[1];
		const output = args[2];
		const opts = parseValueOptions(args.slice(3), "prepare", {
			"--cache-dir": "cacheDir",
			"--ahem-font": "ahemFont",
			"--fallback-aspect-ratio": "fallbackAspectRatio",
		});
		if (opts.fallbackAspectRatio !== undefined) {
			opts.fallbackAspectRatio = Number(opts.fallbackAspectRatio);
		}
		return { command, input, output, opts };
	}

	if (command === "extract") {
		const input = args[1];
		const output = args[2];
		const opts = parseValueOptions(args.slice(3), "extract", {
			"--selector": "selector",
			"--from": "from",
			"--to": "to",
		});
		return { command, input, output, opts };
	}

	if (command === "outline") {
		const input = args[1];
		const opts = { full: false, selectors: false };
		const seen = new Set();
		for (let i = 2; i < args.length; i++) {
			const key = args[i];
			if (key === "--depth") {
				if (seen.has(key)) throw new Error("outline: --depth was provided more than once");
				if (i + 1 >= args.length || args[i + 1] === "") {
					throw new Error("outline: --depth requires a value");
				}
				seen.add(key);
				opts.depth = Number(args[++i]);
			} else if (key === "--full") {
				if (seen.has(key)) throw new Error("outline: --full was provided more than once");
				seen.add(key);
				opts.full = true;
			} else if (key === "--selectors") {
				if (seen.has(key)) {
					throw new Error("outline: --selectors was provided more than once");
				}
				seen.add(key);
				opts.selectors = true;
			} else {
				throw new Error("outline: unknown option '" + key + "'");
			}
		}
		if (!opts.full && opts.depth === undefined) {
			throw new Error("outline requires --depth unless --full is set");
		}
		if (
			opts.depth !== undefined &&
			(!Number.isInteger(opts.depth) || opts.depth < 0)
		) {
			throw new Error("--depth must be a non-negative integer");
		}
		return { command, input, opts };
	}

	process.stderr.write(
		`Usage:\n  node prepare.js prepare <input> <output> [options]\n  node prepare.js extract <input> <output> --selector <sel>\n  node prepare.js outline <input> --depth N [--full] [--selectors]\n`,
	);
	process.exit(1);
}

// ---------------------------------------------------------------------------
// Warnings
// ---------------------------------------------------------------------------

function warn(msg) {
	process.stderr.write(`warning: ${msg}\n`);
}

// ---------------------------------------------------------------------------
// HTTP fetching
// ---------------------------------------------------------------------------

const policy = require("./prepare-policy.json");
const MAX_IMAGE_BYTES = policy.MAX_IMAGE_BYTES.default;
const IMAGE_TRANSFER_DEADLINE_MS = policy.IMAGE_TRANSFER_DEADLINE_MS.default;
const MAX_IMAGE_CACHE_BYTES = policy.MAX_IMAGE_CACHE_BYTES.default;
const MAX_IMAGE_CACHE_ENTRIES = policy.MAX_IMAGE_CACHE_ENTRIES.default;
const IMAGE_CACHE_KEY = /^[a-f0-9]{64}$/;
const IMAGE_CACHE_PART = /^[a-f0-9]{64}\.[a-f0-9]{16}\.part$/;

// One timer covers DNS, redirects and the complete response body. Keep the
// shorter per-socket idle timeout for an unresponsive server.
async function fetchUrl(
	location,
	signal = AbortSignal.timeout(IMAGE_TRANSFER_DEADLINE_MS),
	redirectCount = 0,
	base,
) {
	const url = new URL(location, base);
	if (redirectCount > policy.IMAGE_REDIRECT_CAP.default) throw new Error(`too many redirects: ${url}`);
	if (url.protocol !== "https:" && url.protocol !== "http:") {
		throw new Error(`unsupported image URL protocol: ${url.protocol}`);
	}

	return new Promise((resolve, reject) => {
		const mod = url.protocol === "https:" ? https : http;
		const rejectTransfer = (error) => {
			const seconds = IMAGE_TRANSFER_DEADLINE_MS / 1000;
			reject(signal.aborted
				? new Error(`image transfer exceeded ${seconds}s for ${url}`)
				: error);
		};
		// Some image CDNs 403 node's default UA; present a browser-like one.
		const options = {
			signal,
			timeout: policy.IMAGE_IDLE_TIMEOUT.default,
			headers: {
				"User-Agent": policy.IMAGE_USER_AGENT.default,
			},
		};
		const req = mod.get(url, options, (res) => {
			res.on("error", rejectTransfer);
			if (
				res.statusCode >= 300 &&
				res.statusCode < 400 &&
				res.headers.location
			) {
				resolve(fetchUrl(res.headers.location, signal, redirectCount + 1, url));
				res.destroy();
				return;
			}
			if (res.statusCode !== 200) {
				reject(new Error(`HTTP ${res.statusCode} for ${url}`));
				res.destroy();
				return;
			}
			const contentLength = Number(res.headers["content-length"]);
			if (
				Number.isFinite(contentLength) &&
				contentLength > MAX_IMAGE_BYTES
			) {
				reject(
					new Error(
						"image response exceeds " +
							MAX_IMAGE_BYTES +
							" byte limit for " +
							url,
					),
				);
				res.destroy();
				return;
			}
			const chunks = [];
			let receivedBytes = 0;
			let tooLarge = false;
			res.on("data", (chunk) => {
				if (tooLarge) return;
				receivedBytes += chunk.length;
				if (receivedBytes > MAX_IMAGE_BYTES) {
					tooLarge = true;
					reject(
						new Error(
							"image response exceeds " +
								MAX_IMAGE_BYTES +
								" byte limit for " +
								url,
						),
					);
					res.destroy();
					return;
				}
				chunks.push(chunk);
			});
			res.on("end", () => {
				if (!tooLarge) resolve(Buffer.concat(chunks));
			});
			res.on("aborted", () => rejectTransfer(new Error("incomplete image response for " + url)));
		});
		req.on("error", rejectTransfer);
		req.on("timeout", () => {
			reject(new Error(`timeout fetching ${url}`));
			req.destroy();
		});
	});
}

// ---------------------------------------------------------------------------
// Image cache
// ---------------------------------------------------------------------------

function cacheKey(url) {
	return crypto.createHash("sha256").update(url).digest("hex");
}

function clearInterruptedCacheWrites(cacheDir) {
	// brokkr holds its command lock throughout prepare. Under that lock,
	// these names can only belong to an interrupted invocation.
	for (const entry of fs.readdirSync(cacheDir, { withFileTypes: true })) {
		if (entry.isFile() && IMAGE_CACHE_PART.test(entry.name)) {
			fs.rmSync(path.join(cacheDir, entry.name), { force: true });
		}
	}
}

// The quota covers regular entries named by key. Each name is judged by
// lstat, so a link is never counted, followed or pruned; a name that
// vanished between readdir and lstat is skipped.
function pruneImageCache(cacheDir, protectedPath) {
	const files = [];
	let totalBytes = 0;

	for (const entry of fs.readdirSync(cacheDir)) {
		if (!IMAGE_CACHE_KEY.test(entry)) continue;
		const filePath = path.join(cacheDir, entry);
		let stats;
		try {
			stats = fs.lstatSync(filePath);
		} catch (error) {
			if (error.code === "ENOENT") continue;
			throw error;
		}
		if (!stats.isFile()) continue;
		files.push({ filePath, size: stats.size, modified: stats.mtimeMs });
		totalBytes += stats.size;
	}

	files.sort((a, b) => a.modified - b.modified);
	let totalEntries = files.length;
	for (const file of files) {
		if (totalBytes <= MAX_IMAGE_CACHE_BYTES && totalEntries <= MAX_IMAGE_CACHE_ENTRIES) {
			break;
		}
		if (file.filePath === protectedPath) continue;
		fs.rmSync(file.filePath, { force: true });
		totalBytes -= file.size;
		totalEntries--;
	}
}

function tryPruneImageCache(cacheDir, protectedPath) {
	try {
		pruneImageCache(cacheDir, protectedPath);
	} catch (error) {
		warn(`image cache prune failed: ${error.message}`);
	}
}

// Without both flags an open could follow a link or wait on a FIFO, so the
// cache is never read.
const CACHE_OPEN_FLAGS =
	fs.constants.O_NOFOLLOW !== undefined && fs.constants.O_NONBLOCK !== undefined
		? fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK
		: null;

// A hit is a regular file with one link, opened without following a link
// and read through its descriptor to at most MAX_IMAGE_BYTES. Anything else
// is a miss: only a regular entry that fails to decode is unlinked, any other
// entry is left alone, and publishing a fresh response
// replaces its name by rename, never writing through it. Returns the
// dimensions or null.
function readCachedImage(url, cachePath) {
	if (CACHE_OPEN_FLAGS === null) return null;
	let fd;
	try {
		fd = fs.openSync(cachePath, CACHE_OPEN_FLAGS);
	} catch (error) {
		if (error.code !== "ENOENT" && error.code !== "ELOOP") {
			warn(`cannot open cached image for ${url}: ${error.message}`);
		}
		return null;
	}
	try {
		const stats = fs.fstatSync(fd);
		if (!stats.isFile() || stats.nlink !== 1 || stats.size > MAX_IMAGE_BYTES) {
			return null;
		}
		// One byte past the limit tells a file that grew from one at it.
		const buf = Buffer.alloc(MAX_IMAGE_BYTES + 1);
		let length = 0;
		while (length < buf.length) {
			const n = fs.readSync(fd, buf, length, buf.length - length, null);
			if (n === 0) break;
			length += n;
		}
		if (length > MAX_IMAGE_BYTES) return null;
		let dims;
		try {
			dims = imageDimensions(buf.subarray(0, length));
		} catch (error) {
			warn(`discarding cached image for ${url}: ${error.message}`);
			// unlink removes the name, never a link's target, and the name
			// held this regular file when it was opened.
			try {
				fs.unlinkSync(cachePath);
			} catch (unlinkError) {
				if (unlinkError.code !== "ENOENT") {
					warn(`cannot remove cached image for ${url}: ${unlinkError.message}`);
				}
			}
			return null;
		}
		try {
			const now = new Date();
			fs.futimesSync(fd, now, now);
		} catch (error) {
			warn(`cannot touch cached image for ${url}: ${error.message}`);
		}
		return dims;
	} catch (error) {
		warn(`cannot read cached image for ${url}: ${error.message}`);
		return null;
	} finally {
		fs.closeSync(fd);
	}
}

// Stage beside the entry and rename over it. A failure costs the cache
// entry, not the image: the caller keeps the dimensions.
function publishCachedImage(url, cachePath, buf) {
	const stagedPath = `${cachePath}.${crypto.randomBytes(8).toString("hex")}.part`;
	let fd;
	try {
		fd = fs.openSync(stagedPath, "wx");
	} catch (error) {
		warn(`cannot cache image for ${url}: ${error.message}`);
		return;
	}
	try {
		try {
			fs.writeFileSync(fd, buf);
		} finally {
			fs.closeSync(fd);
		}
		fs.renameSync(stagedPath, cachePath);
	} catch (error) {
		warn(`cannot cache image for ${url}: ${error.message}`);
		try {
			fs.rmSync(stagedPath, { force: true });
		} catch (cleanupError) {
			warn(`cannot remove ${stagedPath}: ${cleanupError.message}`);
		}
	}
}

async function cachedImageDimensions(url, cacheDir) {
	const cachePath = path.join(cacheDir, cacheKey(url));

	tryPruneImageCache(cacheDir, cachePath);
	const cached = readCachedImage(url, cachePath);
	if (cached !== null) return cached;

	const buf = await fetchUrl(url);
	const dims = imageDimensions(buf);
	// Publish, then prune what is actually there, so a failed publish
	// evicts nothing. An interruption between them leaves the cache over
	// quota until the next prune.
	publishCachedImage(url, cachePath, buf);
	tryPruneImageCache(cacheDir, cachePath);
	return dims;
}

// ---------------------------------------------------------------------------
// Gray PNG generation
// ---------------------------------------------------------------------------

const MAX_PLACEHOLDER_PIXELS = 4 * 1024 * 1024;
// pngjs keeps a buffer object per decoded row. A pixel cap alone permits
// millions of rows in a narrow PNG.
const MAX_PLACEHOLDER_EDGE = 16 * 1024;

function fitsPlaceholder({ width, height }) {
	return (
		Number.isSafeInteger(width) &&
		Number.isSafeInteger(height) &&
		width > 0 && height > 0 &&
		width <= MAX_PLACEHOLDER_EDGE && height <= MAX_PLACEHOLDER_EDGE &&
		width <= MAX_PLACEHOLDER_PIXELS / height
	);
}

function boundedPlaceholderDimensions(dims, label, fallback) {
	if (dims && fitsPlaceholder(dims)) return dims;
	const reason = dims ? "invalid or oversized dimensions" : "no dimensions";
	warn(`${label} has ${reason}, using ${fallback.width}x${fallback.height}`);
	return fallback;
}

function grayPngDataUri(width, height) {
	const png = new PNG({ width, height });
	const gray = 0xd0;
	for (let y = 0; y < height; y++) {
		for (let x = 0; x < width; x++) {
			const idx = (width * y + x) << 2;
			png.data[idx] = gray;
			png.data[idx + 1] = gray;
			png.data[idx + 2] = gray;
			png.data[idx + 3] = 0xff;
		}
	}
	const buf = PNG.sync.write(png, { colorType: 2 });
	return `data:image/png;base64,${buf.toString("base64")}`;
}

// ---------------------------------------------------------------------------
// Data-URI decoding
// ---------------------------------------------------------------------------

// Decode a base64 image data URI to a Buffer; null for anything else
// (non-image media type, URL-encoded payload).
function decodeImageDataUri(src) {
	const m = src.match(/^data:image\/[^;,]+;base64,([\s\S]*)$/);
	if (!m) return null;
	if (m[1].length > Math.ceil(MAX_IMAGE_BYTES / 3) * 4) {
		throw new Error("image data URI exceeds the 20 MiB limit");
	}
	return Buffer.from(m[1], "base64");
}

// ---------------------------------------------------------------------------
// Dimension resolution helpers
// ---------------------------------------------------------------------------

// The placeholder keeps only the dimensions of PNG's default image. APNG
// frame decoding would add work per frame without changing the replacement.
function validatePng(buf, { width, height }) {
	// Check the whole zlib stream before handing it to pngjs. Its sync reader
	// can stop at the expected pixel count, and uses an unbounded inflate for
	// interlaced input. Each pixel can use up to 8 bytes plus a row filter byte.
	const compressed = Buffer.allocUnsafe(buf.length);
	let compressedLength = 0;
	let offset = 8; // PNG signature
	let chunkCount = 0;
	let hasPalette = false;
	while (offset + 12 <= buf.length) {
		const length = buf.readUInt32BE(offset);
		const type = buf.toString("latin1", offset + 4, offset + 8);
		const end = offset + 12 + length;
		if (end > buf.length) break;
		// pngjs keeps a slice per IDAT and a JS array per palette entry.
		if (++chunkCount > 65_536) throw new Error("PNG has too many chunks");
		const isHeader = type === "IHDR";
		if (isHeader !== (offset === 8) || (isHeader && length !== 13)) {
			throw new Error("PNG must have one 13-byte IHDR as its first chunk");
		}
		if (type === "PLTE") {
			if (hasPalette || length === 0 || length > 256 * 3 || length % 3 !== 0) {
				throw new Error("PNG has an invalid palette");
			}
			hasPalette = true;
		}
		if (type === "IDAT") {
			compressedLength += buf.copy(
				compressed, compressedLength, offset + 8, end - 4,
			);
		}
		if (type === "IEND") {
			if (length !== 0 || end !== buf.length) break;
			const inflatedLength = inflateSync(compressed.subarray(0, compressedLength), {
				maxOutputLength: width * height * 9,
			}).length;
			const { depth, bpp, interlace } = PNG.sync.read(buf);
			const rowBytes = Math.ceil(width * depth * bpp / 8) + 1;
			if (!interlace && inflatedLength !== height * rowBytes) {
				throw new Error("PNG data does not match its scanline dimensions");
			}
			return;
		}
		offset = end;
	}
	throw new Error("PNG is missing its complete IEND chunk");
}

function imageDimensions(buf) {
	if (buf.length > MAX_IMAGE_BYTES) {
		throw new Error("image exceeds the 20 MiB limit");
	}
	const { width, height, type } = sizeOf(buf);
	const dims = { width, height };
	if (!fitsPlaceholder(dims)) {
		throw new Error("image dimensions are invalid or exceed the placeholder limits");
	}
	// Only bounded dimensions reach the placeholder encoder. Keep image-size's
	// format coverage for non-PNG sources. Requiring a pixel decoder here would
	// send valid inputs from unsupported formats through the size fallback.
	if (type === "png") validatePng(buf, dims);
	return dims;
}

function parsePxValue(val) {
	if (!val) return null;
	val = String(val).trim();
	if (/^\d+(\.\d+)?$/.test(val)) return Math.round(parseFloat(val));
	const m = val.match(/^(\d+(?:\.\d+)?)px$/i);
	return m ? Math.round(parseFloat(m[1])) : null;
}

function dimensionsFromAttributes(el) {
	const w = parsePxValue(el.attr("width"));
	const h = parsePxValue(el.attr("height"));
	return w && h ? { width: w, height: h } : null;
}

function inlineStyleDimensions(el) {
	const style = el.attr("style") || "";
	const width = style.match(/(?:^|;)\s*width\s*:\s*(\d+(?:\.\d+)?px)/i);
	const height = style.match(/(?:^|;)\s*height\s*:\s*(\d+(?:\.\d+)?px)/i);
	return { width: parsePxValue(width?.[1]), height: parsePxValue(height?.[1]) };
}

function singleDimensionFromAttrsOrStyle(el, styleDims) {
	const w = parsePxValue(el.attr("width"));
	const h = parsePxValue(el.attr("height"));
	if (w) return { known: "width", value: w };
	if (h) return { known: "height", value: h };

	if (styleDims.width !== null) return { known: "width", value: styleDims.width };
	if (styleDims.height !== null) return { known: "height", value: styleDims.height };
	return null;
}

function isTrackingPixel(dims) {
	return dims && dims.width <= policy.TRACKING_IMAGE_MAX_EDGE.default && dims.height <= policy.TRACKING_IMAGE_MAX_EDGE.default;
}

function fallbackDimensions(el, fallbackRatio) {
	// Size precedence for unfetchable images.
	const fromAttrs = dimensionsFromAttributes(el);
	if (fromAttrs) return fromAttrs;

	const fromStyle = inlineStyleDimensions(el);
	if (fromStyle.width !== null && fromStyle.height !== null) return fromStyle;

	const single = singleDimensionFromAttrsOrStyle(el, fromStyle);
	if (single) {
		if (single.known === "width") {
			return {
				width: single.value,
				height: Math.round(single.value / fallbackRatio),
			};
		}
		return {
			width: Math.round(single.value * fallbackRatio),
			height: single.value,
		};
	}

	return null;
}

// ---------------------------------------------------------------------------
// SVG dimension resolution
// ---------------------------------------------------------------------------

function svgDimensions(el) {
	const w = parsePxValue(el.attr("width"));
	const h = parsePxValue(el.attr("height"));
	if (w && h) return { width: w, height: h };

	const viewBox = el.attr("viewBox") || el.attr("viewbox");
	if (viewBox) {
		const parts = viewBox.trim().split(/[\s,]+/);
		if (parts.length === 4) {
			const vw = parseFloat(parts[2]);
			const vh = parseFloat(parts[3]);
			if (vw > 0 && vh > 0)
				return { width: Math.round(vw), height: Math.round(vh) };
		}
	}

	const fromStyle = inlineStyleDimensions(el);
	if (fromStyle.width !== null && fromStyle.height !== null) return fromStyle;

	return null;
}

// ---------------------------------------------------------------------------
// CSS background-image replacement
// ---------------------------------------------------------------------------

// The legacy HTML `background` attribute (td/table/body - e.g. Steam's
// blue Points banner td) carries an image URL that Chrome fetches at
// capture time: nondeterministic, and an unfixable divergence until the
// pipeline supports backgrounds. Same policy as the CSS
// background-image strip below: external URLs are removed, data URIs
// are left alone (deterministic, and divergence-stable).
function stripBackgroundAttrs($) {
	$("[background]").each(function () {
		const el = $(this);
		const bg = el.attr("background");
		if (!bg || /^data:/i.test(bg.trim())) return;
		warn(`stripped background attribute: ${bg.slice(0, 80)}`);
		el.removeAttr("background");
	});
}

const postcss = require("postcss");
const parseValue = require("postcss-value-parser");

function parseCss(css) {
	try {
		return postcss.parse(css, { from: undefined });
	} catch (error) {
		if (error.name !== "CssSyntaxError") throw error;
		warn(`matching unparseable CSS by pattern: ${error.reason}`);
		return null;
	}
}

// Email stylesheets often do not parse: an HTML comment around the whole
// sheet is enough. Rewrite the common spellings there, so such a fixture
// still loses its external backgrounds, img background-color hack and author
// fonts.
function rewriteUnparsedCss(css, useAhem) {
	let result = rewriteUnparsedBackgrounds(css).replace(
		/(?<![-\w])background-image\s*:\s*url\(\s*(?!['"]?\s*data:)(?:"[^"]*"|'[^']*'|[^)'"]*)\s*\)/gi,
		(match) => {
			warn(`stripped background-image: ${match.slice(0, 80)}`);
			return "background-image: none";
		},
	);
	// Anchored to a rule boundary, so `.desktop img {` and `.bigimg {` and a
	// shared selector list never match.
	result = result.replace(/(?<=^|[{}]\s*)img\s*\{([^{}]*)\}/gi, (rule, body) => {
		const kept = body
			.split(";")
			.filter((decl) => !/^\s*background-color\s*:/i.test(decl))
			.join(";");
		if (kept === body) return rule;
		return /[^\s;]/.test(kept) ? `img {${kept}}` : "";
	});
	if (useAhem) {
		result = result
			.replace(/@font-face\s*\{[^}]*\}/gi, "")
			.replace(/(?<![-\w])font-family\s*:\s*[^;}]+/gi, (match) =>
				/!\s*important/i.test(match)
					? "font-family: 'ahem' !important"
					: "font-family: 'ahem'",
			);
	}
	return result;
}

// Keep strings, comments and URL tokens intact when finding the end of
// a shorthand in a stylesheet that PostCSS could not parse.
function rewriteUnparsedBackgrounds(css) {
	let start = 0;
	let output = "";
	function append(end) {
		output += css.slice(start, end).replace(/^(\s*background\s*:)([\s\S]*)$/i,
			(_, prefix, value) => prefix + rewriteBackground(value));
	}
	for (const match of css.matchAll(CSS_TOKEN)) {
		if (!/^[{};]$/.test(match[0])) continue;
		append(match.index);
		output += match[0];
		start = match.index + 1;
	}
	append(css.length);
	return output;
}

// Replace the complete image function, including image-set alternatives.
// Leaving the rest of the shorthand intact preserves color and geometry.
function rewriteBackground(value) {
	const parsed = parseValue(value);
	let changed = false;
	for (const node of parsed.nodes) {
		if (node.type !== "function" || !hasExternalImage([node])) continue;
		warn(`stripped background image: ${parseValue.stringify(node).slice(0, 80)}`);
		node.type = "word";
		node.value = "none";
		changed = true;
	}
	return changed ? parsed.toString() : value;
}

function hasExternalImage(nodes) {
	let external = false;
	parseValue.walk(nodes, (node) => {
		if (node.type !== "function") return;
		if (decodeCssEscapes(node.value).toLowerCase() === "url") {
			const url = parseValue.stringify(node.nodes).trim().replace(/^["']/, "").trimStart();
			if (!/^data:/i.test(url)) external = true;
			return false;
		}
		if (/^(?:-webkit-)?image-set$/i.test(node.value)) {
			if (node.nodes.some((part) => part.type === "string" && !/^data:/i.test(part.value.trim())))
				external = true;
		}
	});
	return external;
}

function rewriteCss(root, useAhem) {
	if (useAhem) root.walkAtRules(/^font-face$/i, (rule) => {
		rule.remove();
	});
	root.walkDecls((decl) => {
		const property = decl.prop.toLowerCase();
		if (property === "background") {
			decl.value = rewriteBackground(decl.value);
		} else if (property === "background-image" && hasExternalImage(parseValue(decl.value).nodes)) {
			warn(`stripped background-image: ${decl.value.slice(0, 80)}`);
			decl.value = "none";
		} else if (useAhem && property === "font-family") {
			decl.value = "'ahem'";
		} else if (property === "background-color" && decl.parent.type === "rule" &&
			/^img$/i.test(decl.parent.selector)) {
			const rule = decl.parent;
			decl.remove();
			if (!rule.nodes.length) rule.remove();
		}
	});
	return root.toString();
}

// Keep the author's original spelling, comments and priority outside edits.
// Rewriting author font declarations wins the cascade by not entering it: a
// zero-specificity `* { font-family: 'ahem' !important }` loses to any author
// `!important` font rule. Residual gap: a `font:` shorthand with !important
// (rare in email HTML; the universal rule still catches the ordinary one).
function rewriteStyles($, useAhem) {
	$("style, [style]").each(function () {
		const el = $(this);
		const block = this.name === "style";
		const css = block ? el.html() : el.attr("style");
		if (!css) return;
		const root = parseCss(css);
		const result = root ? rewriteCss(root, useAhem) : rewriteUnparsedCss(css, useAhem);
		if (result === css) return;
		if (block) el.html(result);
		else el.attr("style", result);
	});
}

// ---------------------------------------------------------------------------
// External stylesheet stripping
// ---------------------------------------------------------------------------

const CSS_ESCAPE = String.raw`\\(?:(?:[a-f0-9]{6}|[a-f0-9]{1,5}(?![a-f0-9]))(?:\r\n|[ \t\n\r\f])?|\r\n|[^a-f0-9])`;
const CSS_STRING = String.raw`"(?:${CSS_ESCAPE}|[^"\\\r\n\f])*"|'(?:${CSS_ESCAPE}|[^'\\\r\n\f])*'`;
const CSS_NAME = String.raw`(?:[-\w\u0080-\uFFFF]|${CSS_ESCAPE})+`;
const CSS_COMMENT = String.raw`/\*[\s\S]*?(?:\*/|$)`;
const CSS_SPACE = String.raw`[ \t\n\r\f]`;
const CSS_BARE_URL = String.raw`(?:${CSS_ESCAPE}|[^()"'\\ \t\n\r\f])*`;
const CSS_TOKEN = new RegExp([
	CSS_COMMENT,
	CSS_STRING,
	String.raw`(${CSS_NAME})\(${CSS_SPACE}*(?:(${CSS_STRING})(?:${CSS_SPACE}|${CSS_COMMENT})*|(${CSS_BARE_URL})${CSS_SPACE}*)\)`,
	`@?${CSS_NAME}`,
	String.raw`[^ \t\n\r\f]`,
].join("|"), "gi");
const CSS_ESCAPE_RE = new RegExp(CSS_ESCAPE, "gi");

function decodeCssEscapes(value) {
	return value.replace(CSS_ESCAPE_RE, (escape) => {
		const escaped = escape.slice(1);
		const hex = escaped.match(/^[a-f0-9]{1,6}/i);
		if (!hex) return /^[\r\n\f]/.test(escaped) ? "" : escaped;
		const code = parseInt(hex[0], 16);
		if (!code || code > 0x10ffff || (code >= 0xd800 && code <= 0xdfff)) {
			return "\ufffd";
		}
		return String.fromCodePoint(code);
	});
}

function cssImportUrl(token, functionName, argument) {
	let value = token;
	if (functionName && decodeCssEscapes(functionName).toLowerCase() === "url") {
		value = argument;
	} else if (token[0] !== '"' && token[0] !== "'") {
		return null;
	}
	if (value[0] === '"' || value[0] === "'") value = value.slice(1, -1);
	return decodeCssEscapes(value).trimStart();
}

function stripCssImports(css) {
	if (!css.includes("@")) return css;

	// Scan top-level statements so comments, strings and import qualifiers can
	// contain semicolons and braces without ending the rule.
	const groups = [];
	let pending = null;
	let copiedUntil = 0;
	let output = "";
	function removeImport(end) {
		if (typeof pending?.url !== "string" || /^data:/i.test(pending.url)) return;
		warn(`stripped @import: ${pending.url.slice(0, 80)}`);
		output += css.slice(copiedUntil, pending.start);
		copiedUntil = end;
	}

	for (const match of css.matchAll(CSS_TOKEN)) {
		const [token, functionName, quotedArgument, bareArgument] = match;
		if (token.startsWith("/*")) continue;
		if (pending && pending.url === undefined) {
			pending.url = cssImportUrl(token, functionName, quotedArgument ?? bareArgument);
		}

		if (groups.length === 0) {
			if (token === ";") {
				removeImport(match.index + 1);
				pending = null;
			} else if (token === "{") {
				pending = null;
			} else if (
				!pending && token[0] === "@" && decodeCssEscapes(token).toLowerCase() === "@import"
			) {
				pending = { start: match.index };
			}
		}
		if (token === "(") groups.push(")");
		else if (token === "[") groups.push("]");
		else if (token === "{") groups.push("}");
		else if (token === groups.at(-1)) groups.pop();
	}
	if (groups.length === 0) removeImport(css.length);
	return output + css.slice(copiedUntil);
}

function stylesheetHref(el) {
	if (el[0].name !== "link") return "";
	const rel = (el.attr("rel") || "").toLowerCase().split(/[ \t\n\r\f]+/);
	return rel.includes("stylesheet") ? (el.attr("href") || "").trim() : "";
}

function stripExternalStylesheets($) {
	$("link[href][rel]").each(function () {
		const el = $(this);
		const href = stylesheetHref(el);
		if (href && !/^data:/i.test(href)) {
			warn(`stripped stylesheet link: ${href.slice(0, 80)}`);
			el.remove();
		}
	});
	$("style").each(function () {
		const el = $(this);
		const css = el.html();
		if (!css) return;
		const replaced = stripCssImports(css);
		if (replaced !== css) el.html(replaced);
	});
}

// ---------------------------------------------------------------------------
// Ahem font injection
// ---------------------------------------------------------------------------

// The caller has already rewritten the author's font declarations and faces
// (rewriteStyles).
function injectAhemFont($, ahemFontPath) {
	const fontData = fs.readFileSync(ahemFontPath);
	const b64 = fontData.toString("base64");
	const ext = path.extname(ahemFontPath).toLowerCase();
	const format =
		ext === ".woff2" ? "woff2" : ext === ".woff" ? "woff" : "truetype";
	const mime =
		ext === ".woff2"
			? "font/woff2"
			: ext === ".woff"
				? "font/woff"
				: "font/ttf";

	const styleContent = `
@font-face {
  font-family: 'ahem';
  src: url('data:${mime};base64,${b64}') format('${format}');
  font-weight: normal;
  font-style: normal;
}
* { font-family: 'ahem' !important; }
`;

	// Insert as the first <style> block in <head>.
	const head = $("head");
	if (head.length) {
		head.prepend(`<style>${styleContent}</style>`);
	}
}

// ---------------------------------------------------------------------------
// <picture>/<source> unwrapping
// ---------------------------------------------------------------------------

function unwrapPictureElements($) {
	$("picture").each(function () {
		const picture = $(this);
		const img = picture.find("img").first();
		if (img.length) {
			picture.replaceWith(img);
		} else {
			picture.remove();
		}
	});
}

// ---------------------------------------------------------------------------
// HTML pretty-printer
// ---------------------------------------------------------------------------

const VOID_ELEMENTS = new Set([
	"area",
	"base",
	"br",
	"col",
	"embed",
	"hr",
	"img",
	"input",
	"link",
	"meta",
	"param",
	"source",
	"track",
	"wbr",
]);

// Superset of the element scorer's `is_inline_tag` (src/litehtml/compare.rs)
// plus `br`/`img`: every tag the pipeline treats as inline must be here, or
// the pretty-printer lays it out as a block and invents whitespace around it
// (`<font>` in old email HTML is the common case). Keep the two in sync.
const INLINE_ELEMENTS = new Set([
	"a",
	"abbr",
	"b",
	"bdi",
	"bdo",
	"big",
	"br",
	"cite",
	"code",
	"data",
	"del",
	"dfn",
	"em",
	"font",
	"i",
	"img",
	"ins",
	"kbd",
	"mark",
	"output",
	"q",
	"rp",
	"rt",
	"ruby",
	"s",
	"samp",
	"small",
	"span",
	"strong",
	"sub",
	"sup",
	"time",
	"u",
	"var",
	"wbr",
]);

const RAW_CONTENT_ELEMENTS = new Set(["script", "style"]);

function prettyPrint($) {
	const root = $.root();
	const lines = [];
	serializeChildren(root, 0, lines, $);
	return lines.join("\n") + "\n";
}

function isInlineLevelNode(node) {
	if (node.type === "text" || node.type === "comment") return true;
	return node.type === "tag" && INLINE_ELEMENTS.has(node.name);
}

function serializeChildren(parent, depth, lines, $) {
	const contents = parent.contents().toArray();
	const indent = "  ".repeat(depth);
	let i = 0;
	while (i < contents.length) {
		if (isInlineLevelNode(contents[i])) {
			// Emit a run of consecutive inline/text siblings verbatim on
			// one line. Whitespace BETWEEN inline siblings is inside the
			// run and survives exactly - re-indenting used to turn
			// `<span>a</span><span>b</span>` into two lines, inventing a
			// space the renderer has fixture-driven logic about. Only the
			// run's outer edges are trimmed (block-boundary whitespace,
			// which collapses anyway).
			let run = "";
			while (i < contents.length && isInlineLevelNode(contents[i])) {
				run += $.html($(contents[i]));
				i++;
			}
			const trimmed = run.trim();
			if (trimmed) lines.push(indent + trimmed);
		} else {
			serializeNode($(contents[i]), depth, lines, $);
			i++;
		}
	}
}

function serializeNode(node, depth, lines, $) {
	const type = node[0] && node[0].type;
	const indent = "  ".repeat(depth);

	if (type === "directive") {
		// Doctype
		lines.push(`${indent}${node.toString().trim()}`);
		return;
	}

	// Text and comments never get here: serializeChildren emits them in runs.
	// htmlparser2 uses type 'script'/'style' for those elements, not 'tag'.
	if (type !== "tag" && type !== "script" && type !== "style") return;

	const tagName = node[0].name;
	const attrs = serializeAttributes(node);
	const attrStr = attrs ? " " + attrs : "";

	if (VOID_ELEMENTS.has(tagName)) {
		lines.push(`${indent}<${tagName}${attrStr}>`);
		return;
	}

	if (RAW_CONTENT_ELEMENTS.has(tagName)) {
		lines.push(`${indent}<${tagName}${attrStr}>${node.html() ?? ""}</${tagName}>`);
		return;
	}

	// Check if all children are inline/text (short content can go on one line).
	const children = node.contents();
	const childCount = children.length;
	if (childCount === 0) {
		lines.push(`${indent}<${tagName}${attrStr}></${tagName}>`);
		return;
	}

	// All-inline content stays verbatim on one line regardless of length:
	// re-serializing long inline runs onto indented lines introduced
	// whitespace between inline siblings that had none, and dropped
	// whitespace-only text nodes between elements.
	const allInline = isAllInlineContent(children);
	if (allInline) {
		lines.push(`${indent}<${tagName}${attrStr}>${node.html()}</${tagName}>`);
		return;
	}

	lines.push(`${indent}<${tagName}${attrStr}>`);
	serializeChildren(node, depth + 1, lines, $);
	lines.push(`${indent}</${tagName}>`);
}

function isAllInlineContent(children) {
	return children.toArray().every(isInlineLevelNode);
}

function serializeAttributes(node) {
	const attribs = node[0].attribs;
	if (!attribs) return "";
	const parts = [];
	for (const [key, val] of Object.entries(attribs)) {
		if (val === "") {
			parts.push(key);
		} else {
			// parse5 returns decoded values. Escape ampersands before quotes.
			const escaped = val.replace(/&/g, "&amp;").replace(/"/g, "&quot;");
			parts.push(`${key}="${escaped}"`);
		}
	}
	return parts.join(" ");
}

async function loadFixtureHtml(input, sourceCodeLocationInfo = false) {
	// Selectors, parent context and CSS rewrites still need the full tree.
	// Feed the parser UTF-8 chunks to avoid buffering the source separately.
	let parser;
	const parsed = new Promise((resolve, reject) => {
		parser = cheerio.stringStream(
			{ decodeEntities: false, sourceCodeLocationInfo },
			(error, $) => {
				if (error) reject(error);
				else resolve($);
			},
		);
	});
	const [$] = await Promise.all([
		parsed,
		pipeline(fs.createReadStream(input, { encoding: "utf-8" }), parser),
	]);
	return $;
}

function writeFixtureHtml(output, html) {
	fs.mkdirSync(path.dirname(output), { recursive: true });
	// Follow final symlinks as writeFile does, even if the target is absent.
	// Keep the link targets and staging paths as filesystem bytes.
	const slash = 0x2f;
	const parentPrefix = (file) => file.subarray(0, file.lastIndexOf(slash) + 1);
	let target = Buffer.from(output);
	let stat = fs.lstatSync(target, { throwIfNoEntry: false });
	for (let links = 0; stat?.isSymbolicLink(); links++) {
		if (links === 40) throw new Error(`too many symbolic links: ${output}`);
		const link = fs.readlinkSync(target, { encoding: "buffer" });
		// Keep ".." for the filesystem to resolve across parent symlinks.
		target = link[0] === slash ? link : Buffer.concat([parentPrefix(target), link]);
		stat = fs.lstatSync(target, { throwIfNoEntry: false });
	}
	// Device and pipe destinations have stream semantics. Replacing their
	// directory entries would destroy the destination.
	if (stat && !stat.isFile()) {
		fs.writeFileSync(target, html, "utf-8");
		return;
	}
	if (stat) fs.accessSync(target, fs.constants.W_OK);

	const name = `.brokkr-html-${crypto.randomBytes(12).toString("hex")}.part`;
	const staged = Buffer.concat([parentPrefix(target), Buffer.from(name)]);
	const fd = fs.openSync(staged, "wx", stat ? 0o600 : 0o666);
	try {
		try {
			fs.writeFileSync(fd, html, "utf-8");
			if (stat) fs.fchmodSync(fd, stat.mode & 0o777);
			fs.fsyncSync(fd);
		} finally {
			fs.closeSync(fd);
		}
		fs.renameSync(staged, target);
	} catch (error) {
		try {
			fs.unlinkSync(staged);
		} catch {
			// Preserve the write or publication error.
		}
		throw error;
	}
}

// ---------------------------------------------------------------------------
// Prepare command
// ---------------------------------------------------------------------------

async function cmdPrepare(input, output, opts) {
	const $ = await loadFixtureHtml(input);

	const cacheDir = opts.cacheDir;
	const ahemFont = opts.ahemFont;
	const fallbackRatio = opts.fallbackAspectRatio;
	if (!Number.isFinite(fallbackRatio) || fallbackRatio <= 0) {
		throw new Error("--fallback-aspect-ratio must be a finite number greater than zero");
	}

	if (cacheDir) {
		fs.mkdirSync(cacheDir, { recursive: true });
		clearInterruptedCacheWrites(cacheDir);
	}

	// 1. Unwrap <picture>/<source> elements.
	unwrapPictureElements($);

	// 2. Process <img> elements.
	const imgs = $("img").toArray();
	for (const imgEl of imgs) {
		const el = $(imgEl);
		el.removeAttr("srcset");
		// The cache key is a hash of this spelling, so only the scheme's case
		// is normalized: anything more would orphan existing cache entries.
		const src = el.attr("src")?.trim().replace(/[\t\n\r]/g, "")
			.replace(/^https?:/i, (scheme) => scheme.toLowerCase());
		if (!src) continue;

		let dims = null;

		if (/^data:/i.test(src)) {
			// Pre-existing data-URI images get normalized too: a JPEG/GIF
			// data URI left as-is means Chrome renders the real image while
			// the pipeline cannot even read its dimensions (it only parses
			// PNG headers) - a guaranteed divergence no renderer work can
			// fix. Re-encode all image content to the gray placeholder.
			// (Idempotent on already-prepared fixtures: gray in, gray out.)
			try {
				const decoded = decodeImageDataUri(src);
				if (!decoded) continue; // non-image or non-base64 data URI
				dims = imageDimensions(decoded);
			} catch (e) {
				warn(`could not read dimensions from data URI: ${e.message}`);
			}
		} else if (/^https?:\/\//i.test(src)) {
			// Try to fetch and read natural dimensions.
			if (cacheDir) {
				try {
					dims = await cachedImageDimensions(src, cacheDir);
				} catch (e) {
					warn(`could not get image dimensions from ${src}: ${e.message}`);
				}
			}
		} else {
			// Keep other schemes and relative sources. The input may have no
			// page URL against which to resolve them.
			continue;
		}

		// Fallback dimension chain.
		if (!dims) {
			dims = boundedPlaceholderDimensions(
				fallbackDimensions(el, fallbackRatio),
				src.slice(0, 60),
				{ width: policy.IMAGE_FALLBACK_WIDTH.default, height: policy.IMAGE_FALLBACK_HEIGHT.default },
			);
		}

		// Tracking pixel detection.
		if (isTrackingPixel(dims)) {
			dims = { width: 1, height: 1 };
		}

		// Replace src with gray PNG data URI.
		const dataUri = grayPngDataUri(dims.width, dims.height);
		el.attr("src", dataUri);

		// Fill in width/height only when the author provided neither.
		// The natural size is already carried by the placeholder PNG
		// itself; overwriting an author's `<img width="300">` with the
		// fetched 600x400 lays out differently from the real email, and
		// adding a height next to an author width would defeat the
		// aspect-ratio scaling the real image gets.
		if (!el.attr("width") && !el.attr("height")) {
			el.attr("width", String(dims.width));
			el.attr("height", String(dims.height));
		}
	}

	// 3. Replace inline <svg> elements.
	$("svg").each(function () {
		const el = $(this);
		const dims = boundedPlaceholderDimensions(
			svgDimensions(el),
			"inline SVG",
			{ width: policy.SVG_FALLBACK_WIDTH.default, height: policy.SVG_FALLBACK_HEIGHT.default },
		);
		const dataUri = grayPngDataUri(dims.width, dims.height);
		const img = $(
			`<img src="${dataUri}" width="${dims.width}" height="${dims.height}">`,
		);
		el.replaceWith(img);
	});

	// 4. Strip external stylesheets before rewriting the remaining CSS.
	stripExternalStylesheets($);

	// 5. Strip legacy `background` attributes, then rewrite the CSS: external
	// background images, the img background-color hack and, with Ahem, fonts.
	stripBackgroundAttrs($);
	rewriteStyles($, Boolean(ahemFont));

	// 6. Inject Ahem, only after removing author font faces.
	if (ahemFont) {
		injectAhemFont($, ahemFont);
	}

	// 7. Pretty-print and write output.
	writeFixtureHtml(output, prettyPrint($));
}

// ---------------------------------------------------------------------------
// Extract command
// ---------------------------------------------------------------------------

function resolveOne($, selector, label) {
	const matches = $(selector);
	if (matches.length === 0) {
		process.stderr.write(
			`error: ${label} selector '${selector}' matched no elements\n`,
		);
		process.exit(1);
	}
	if (matches.length > 1) {
		const paths = [];
		matches.each(function () {
			const el = $(this);
			const tag = this.name;
			const id = el.attr("id");
			const cls = el.attr("class");
			let desc = tag;
			if (id) desc += `#${id}`;
			if (cls) desc += `.${cls.split(/\s+/).join(".")}`;
			paths.push(desc);
		});
		process.stderr.write(
			`error: ${label} selector '${selector}' matched ${matches.length} elements:\n`,
		);
		for (const p of paths) {
			process.stderr.write(`  ${p}\n`);
		}
		process.exit(1);
	}
	return matches.first();
}

function isHeadContext(el) {
	const tag = el[0].name;
	return tag === "style" || tag === "meta" || /^data:/i.test(stylesheetHref(el));
}

function buildExtractedDoc($, targets) {
	let keep = new Set(targets);
	let parent = $(targets[0]).parent();
	while (parent.length && parent[0].name && parent[0].name !== "html") {
		const tag = parent[0].name;
		for (const child of parent.contents().toArray()) {
			if (keep.has(child)) continue;
			if (tag === "head" && isHeadContext($(child))) continue;
			// Keep explicit column definitions. Other rows stay outside the
			// extraction because their contents are outside the selected range.
			if (tag === "table" && child.name === "colgroup") continue;
			if (tag === "tr" && (child.name === "td" || child.name === "th")) {
				// Empty sibling cells in place to preserve column order and spans.
				$(child).empty();
			} else {
				$(child).remove();
			}
		}
		keep = new Set(parent.toArray());
		parent = parent.parent();
	}

	if (keep.has($("body")[0])) {
		$("head").contents().filter((_, node) => !isHeadContext($(node))).remove();
	} else if (keep.has($("head")[0])) {
		$("body").empty();
	}
	return prettyPrint($);
}

async function cmdExtract(input, output, opts) {
	const $ = await loadFixtureHtml(input);

	if (opts.from && opts.to) {
		// Range extraction: --from / --to
		const fromEl = resolveOne($, opts.from, "--from");
		const toEl = resolveOne($, opts.to, "--to");

		// Find the closest common ancestor.
		// Build ancestor sets for both elements, then find where they diverge.
		function ancestorPath(el) {
			const path = [];
			let cur = el;
			while (cur.length && cur[0].name !== "html") {
				path.unshift(cur[0]);
				cur = cur.parent();
			}
			return path;
		}

		const fromPath = ancestorPath(fromEl);
		const toPath = ancestorPath(toEl);

		// Walk both paths to find the deepest common node.
		let commonDepth = 0;
		while (
			commonDepth < fromPath.length &&
			commonDepth < toPath.length &&
			fromPath[commonDepth] === toPath[commonDepth]
		) {
			commonDepth++;
		}

		if (commonDepth === 0) {
			process.stderr.write("error: --from and --to share no common ancestor\n");
			process.exit(1);
		}

		const commonAncestorNode = fromPath[commonDepth - 1];
		const commonAncestor = $(commonAncestorNode);

		// The children of the common ancestor that contain --from and --to.
		const fromChild =
			commonDepth < fromPath.length ? fromPath[commonDepth] : fromEl[0];
		const toChild = commonDepth < toPath.length ? toPath[commonDepth] : toEl[0];

		const siblings = commonAncestor.contents().toArray();
		const fromIndex = siblings.indexOf(fromChild);
		const toIndex = siblings.indexOf(toChild);
		if (fromIndex < 0 || toIndex < fromIndex) {
			process.stderr.write(
				"error: --from element does not appear before --to in document order within their common ancestor\n",
			);
			process.exit(1);
		}

		writeFixtureHtml(output, buildExtractedDoc($, siblings.slice(fromIndex, toIndex + 1)));
	} else if (opts.selector) {
		// Single element extraction: --selector
		const target = resolveOne($, opts.selector, "--selector");
		writeFixtureHtml(output, buildExtractedDoc($, target.toArray()));
	} else {
		process.stderr.write("error: --selector or --from/--to is required\n");
		process.exit(1);
	}
}

// ---------------------------------------------------------------------------
// Outline command
// ---------------------------------------------------------------------------

const ZERO_WIDTH_RE =
	/^[\s\u200B\u200C\u200D\u2060\uFEFF\u202A-\u202E\u2061-\u2064]*$/;

function isHiddenElement(el) {
	const style = el.attr("style");
	if (!style) return false;
	const root = parseCss(style);
	if (!root) {
		return /(?<![-\w])display\s*:\s*none/i.test(style) ||
			(/(?<![-\w])max-height\s*:\s*0(?:px|em|rem|%)?\s*(?:[;!]|$)/i.test(style) &&
				/(?<![-\w])overflow\s*:\s*hidden/i.test(style));
	}
	const values = new Map();
	for (const decl of root.nodes) {
		if (decl.type !== "decl") continue;
		const key = decl.prop.toLowerCase();
		if (!decl.important && values.get(key)?.important) continue;
		values.set(key, decl);
	}
	const value = (key) => values.get(key)?.value.trim().toLowerCase();
	return value("display") === "none" ||
		(/^0(?:px|em|rem|%)?$/.test(value("max-height")) && value("overflow") === "hidden");
}

function isTrackingImg(el) {
	// Outline hides the 1x1 placeholders produced by prepare. Its input can
	// also be raw HTML, where a 2x2 or 3x3 author image is worth showing.
	const w = parsePxValue(el.attr("width"));
	const h = parsePxValue(el.attr("height"));
	return w && h && w <= policy.OUTLINE_TRACKING_MAX_EDGE.default && h <= policy.OUTLINE_TRACKING_MAX_EDGE.default;
}

function isEmptySpacer(el) {
	return el.children().length === 0 && ZERO_WIDTH_RE.test(el.text());
}

function isSectionMarker(el) {
	const style = el.attr("style") || "";
	const tag = el[0] && el[0].name;
	if (/max-width\s*:\s*6\d\dpx/i.test(style)) return true;
	if (tag === "table" && el.parent().length && el.parent()[0].name === "body")
		return true;
	return false;
}

function stylePreview(el) {
	const style = el.attr("style");
	if (!style) return "";
	// Extract the most layout-relevant property.
	const maxW = style.match(/max-width\s*:\s*[^;]+/i);
	if (maxW) return maxW[0].trim();
	const w = style.match(/width\s*:\s*[^;]+/i);
	if (w) return w[0].trim();
	const display = style.match(/display\s*:\s*[^;]+/i);
	if (display) return display[0].trim();
	const width = policy.OUTLINE_PREVIEW_WIDTH.default;
	return style.length > width ? style.slice(0, width - 3) + "..." : style;
}

function imgDimsLabel(el) {
	const w = el.attr("width");
	const h = el.attr("height");
	if (w && h) return `${w}x${h}`;
	return "";
}

function directText(el) {
	// Direct text children only (not nested element text).
	let text = "";
	el.contents().each(function () {
		if (this.type === "text") text += this.data;
	});
	return text.trim();
}

function textPreview(el) {
	const text = directText(el);
	if (!text) return "";
	const width = policy.OUTLINE_PREVIEW_WIDTH.default;
	return text.length > width ? `"${text.slice(0, width - 3)}..."` : `"${text}"`;
}

// Yield descendants in document order with an explicit stack. The filter
// can skip a whole subtree, for example a hidden element in the outline.
function* outlineElements(root, $, include) {
	const stack = [root.children().toArray().values()];
	while (stack.length) {
		const { value, done } = stack[stack.length - 1].next();
		if (done) {
			stack.pop();
			continue;
		}
		const el = $(value);
		if (include && !include(el)) continue;
		yield { el, depth: stack.length - 1 };
		const children = el.children();
		if (children.length) stack.push(children.toArray().values());
	}
}

function sectionSummary(el, $) {
	// Scan descendants for first image and first meaningful text.
	const annotations = [];
	let foundImg = false;
	let foundText = false;

	for (const { el: ch } of outlineElements(el, $)) {
		if (ch[0].name === "img" && !foundImg) {
			const w = ch.attr("width");
			const h = ch.attr("height");
			const trackingEdge = policy.OUTLINE_TRACKING_MAX_EDGE.default;
			if (w && h && !(parseInt(w, 10) <= trackingEdge && parseInt(h, 10) <= trackingEdge)) {
				annotations.push(`img ${w}x${h}`);
				foundImg = true;
			}
		}
		if (!foundText) {
			const text = directText(ch);
			if (text && !ZERO_WIDTH_RE.test(text)) {
				const width = policy.OUTLINE_DESCENDANT_WIDTH.default;
				const preview = text.length > width ? text.slice(0, width - 3) + "..." : text;
				annotations.push(`"${preview}"`);
				foundText = true;
			}
		}
		if (foundImg && foundText) break;
	}
	return annotations.length > 0 ? annotations.join(", ") : "";
}

function escapeCssIdentifier(value) {
	return value.replace(/^-?\d|^-$|[^A-Za-z0-9_-]/gu, (chars) =>
		Array.from(chars, (char) => `\\${char.codePointAt(0).toString(16)} `).join(""),
	);
}

function buildSelectorForSection(el, $) {
	const parts = [];
	let current = el;
	for (;;) {
		const node = current[0];
		const id = current.attr("id");
		if (id) {
			const anchor = `#${escapeCssIdentifier(id)}`;
			const matches = $(anchor);
			if (matches.length === 1 && matches[0] === node) {
				return [anchor, ...parts].join(" > ");
			}
		}
		if (node.name === "body") return ["html > body", ...parts].join(" > ");

		const parent = current.parent();
		const siblings = parent.children();
		const firstClass = (current.attr("class") || "").split(/[ \t\n\r\f]+/).find(Boolean);
		let part = escapeCssIdentifier(node.name);
		if (firstClass) part += `.${escapeCssIdentifier(firstClass)}`;
		const matches = siblings.filter(part);
		if (matches.length !== 1 || matches[0] !== node) {
			const position = siblings.toArray().indexOf(node) + 1;
			part = `:nth-child(${position})`;
		}
		parts.unshift(part);
		current = parent;
	}
}

async function cmdOutline(input, opts) {
	const $ = await loadFixtureHtml(input, true);

	const maxDepth = opts.full ? Infinity : opts.depth;
	const showSelectors = opts.selectors;

	function lineNumberFor(el) {
		const loc = el[0] && el[0].sourceCodeLocation;
		return loc ? loc.startLine : null;
	}

	const sections = [];
	let printed = false;

	function visible(el) {
		const tag = el[0].name;
		// Skip non-layout elements.
		if (
			tag === "style" ||
			tag === "script" ||
			tag === "meta" ||
			tag === "link" ||
			tag === "head"
		)
			return false;

		// Skip hidden elements.
		if (isHiddenElement(el)) return false;

		// Skip empty spacers.
		if ((tag === "div" || tag === "span") && isEmptySpacer(el)) return false;

		// Skip tracking pixels.
		return tag !== "img" || !isTrackingImg(el);
	}

	for (const { el, depth } of outlineElements($("body"), $, visible)) {
		const tag = el[0].name;
		const isSection = isSectionMarker(el);
		// Depth limits ordinary rows. Keep scanning for deeper section
		// markers, whose selectors may be used for extraction.
		if (depth >= maxDepth && !isSection) continue;

		const lineNum = lineNumberFor(el);
		const lineLabel = lineNum ? `L${String(lineNum).padStart(3)}` : "    ";

		// Build tree prefix.
		let prefix;
		if (depth === 0 || isSection) {
			prefix = "\u250c"; // ┌
		} else {
			prefix = "\u2502 ".repeat(Math.max(0, depth - 1)) + "\u2514 "; // │ ... └
		}

		// Build description.
		let desc = tag;
		const id = el.attr("id");
		if (id) desc += `#${id}`;
		const cls = el.attr("class");
		if (cls) {
			const classes = cls.trim().split(/\s+/).slice(0, 3).join(".");
			desc += `.${classes}`;
		}

		const stylePrev = stylePreview(el);
		if (stylePrev) desc += `  ${stylePrev}`;

		if (tag === "img") {
			const dims = imgDimsLabel(el);
			if (dims) desc = `img ${dims}`;
		}

		const textPrev = textPreview(el);
		if (textPrev) desc += `  ${textPrev}`;

		if (isSection) {
			const summary = sectionSummary(el, $);
			desc += "  [SECTION]";
			if (summary) desc += `  ${summary}`;
			if (showSelectors) sections.push(el);
		}

		printed = true;
		if (!process.stdout.write(`${lineLabel}  ${prefix} ${desc}\n`)) {
			await once(process.stdout, "drain");
		}
	}

	if (!printed) process.stdout.write("\n");

	// Selector hints.
	if (sections.length > 0) {
		process.stdout.write("\nSuggested selectors:\n");
		for (const el of sections) {
			const selector = buildSelectorForSection(el, $);
			const lineNum = lineNumberFor(el);
			const lineLabel = lineNum ? `L${lineNum}` : "";
			if (!process.stdout.write(`  ${lineLabel.padEnd(6)} ${selector}\n`)) {
				await once(process.stdout, "drain");
			}
		}
	}
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

async function main() {
	const parsed = parseArgs(process.argv);

	if (parsed.command === "prepare") {
		await cmdPrepare(parsed.input, parsed.output, parsed.opts);
	} else if (parsed.command === "extract") {
		await cmdExtract(parsed.input, parsed.output, parsed.opts);
	} else if (parsed.command === "outline") {
		await cmdOutline(parsed.input, parsed.opts);
	}
}

main().catch((err) => {
	process.stderr.write(`error: ${err.message}\n`);
	process.exit(1);
});
