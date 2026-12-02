import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const root = new URL("../", import.meta.url);
const design = readFileSync(new URL("frontend/public/design/index.html", root), "utf8").replace(/\r\n?/g, "\n");
const hashes = (tag) => [...design.matchAll(new RegExp(`<${tag}\\b[^>]*>([\\s\\S]*?)</${tag}>`, "gi"))]
  .filter(([, block]) => block.trim())
  .map(([, block]) => `'sha256-${createHash("sha256").update(block).digest("base64")}'`);
const identity = "https://accounts.google.com/gsi/";
function contentPolicy(apiOrigin) {
  if (apiOrigin) {
    const url = new URL(apiOrigin);
    if (url.protocol !== "https:" || url.origin !== apiOrigin) {
      throw new Error("Use a canonical HTTPS API origin.");
    }
  }
  return [
    "default-src 'none'",
    "base-uri 'none'",
    "object-src 'none'",
    "frame-ancestors 'none'",
    "form-action 'self'",
    ["script-src", "'self'", identity + "client", ...hashes("script")].join(" "),
    ["style-src", "'self'", "https://fonts.googleapis.com", identity + "style", ...hashes("style")].join(" "),
    "font-src 'self' https://fonts.gstatic.com",
    "img-src 'self' https: data: blob:",
    "media-src 'self' https: blob:",
    ["connect-src", "'self'", identity, apiOrigin].filter(Boolean).join(" "),
    `frame-src ${identity}`,
  ].join("; ");
}

export function consoleSecurityHeaders(apiOrigin) {
  return {
    "Content-Security-Policy": contentPolicy(apiOrigin),
    "X-Content-Type-Options": "nosniff",
    "X-Frame-Options": "DENY",
    "Referrer-Policy": "strict-origin-when-cross-origin",
  };
}
export const releaseManifestHeaders = { "Cache-Control": "no-store" };

function cloudflareHeaders(apiOrigin, noindex) {
  const headers = consoleSecurityHeaders(apiOrigin);
  if (noindex) headers["X-Robots-Tag"] = "noindex";
  return [["/*", headers], ["/release.json", releaseManifestHeaders]]
    .map(([route, headers]) =>
      [route, ...Object.entries(headers).map(([name, value]) => `  ${name}: ${value}`)].join("\n"))
    .join("\n\n") + "\n";
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const cloudflare = process.argv[2] === "--cloudflare";
  const args = process.argv.slice(cloudflare ? 3 : 2);
  const noindex = cloudflare && args[0] === "--noindex";
  if (noindex) args.shift();
  if (args.length && (args.length !== 2 || args[0] !== "--api-origin" || !args[1])) {
    throw new Error("Usage: node scripts/console_security_headers.mjs [--cloudflare [--noindex]] [--api-origin HTTPS_ORIGIN]");
  }
  if (cloudflare) {
    process.stdout.write(cloudflareHeaders(args[1], noindex));
  } else {
    process.stdout.write(JSON.stringify({
      console: consoleSecurityHeaders(args[1]),
      release_manifest: releaseManifestHeaders,
    }, null, 2) + "\n");
  }
}
