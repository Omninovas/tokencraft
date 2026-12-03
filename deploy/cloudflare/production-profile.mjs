import { readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { stagesStripeCheckout } from "./gateway-runtime.mjs";

export function activeVersion(deployments) {
  const active = [...deployments].sort((a, b) => Date.parse(b.created_on) - Date.parse(a.created_on))[0];
  const version = active?.versions?.[0];
  if (active?.versions?.length !== 1 || version?.percentage !== 100 ||
      !/^[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}$/i.test(version.version_id)) {
    throw new Error("Production must have a single active Worker version to preserve its inference profile");
  }
  return version.version_id;
}

export function productionProfile(mode, version) {
  if (mode === "none") return { fal: false, artcraft: false };
  if (mode === "fal") return { fal: true, artcraft: false };
  if (mode === "artcraft") return { fal: false, artcraft: true };
  if (mode === "both") return { fal: true, artcraft: true };
  if (mode !== "preserve") throw new Error("Unknown Cloudflare inference profile");
  const bindings = version?.resources?.bindings;
  if (!Array.isArray(bindings)) throw new Error("The active Worker configuration is unavailable");
  const binding = (name) => {
    const matches = bindings.filter((item) => item.name === name);
    if (matches.length > 1 || (matches.length &&
        (matches[0].type !== "plain_text" || typeof matches[0].text !== "string"))) {
      throw new Error("The active Worker has an unsupported inference configuration");
    }
    return matches[0]?.text;
  };
  const artcraft = binding("TOKENCRAFT_ARTCRAFT_INFERENCE");
  const catalog = binding("TOKENCRAFT_PROVIDER_CATALOG");
  if (artcraft !== undefined && artcraft !== "true") {
    throw new Error("The active Worker has an unsupported ArtCraft inference setting");
  }
  if (catalog !== undefined) {
    let managed;
    try {
      managed = JSON.parse(catalog);
    } catch {
      throw new Error("The active Worker has an invalid managed catalog");
    }
    const offers = Array.isArray(managed?.offers) ? managed.offers.map((offer) => offer?.id).sort() : [];
    if (managed?.version !== 1 || offers[0] !== "fal_flux_schnell" ||
        (offers.length !== 1 && !(offers.length === 2 && offers[1] === "fal_gpt_41_mini"))) {
      throw new Error("The active Worker has an unsupported managed catalog");
    }
  }
  return { fal: catalog !== undefined, artcraft: artcraft === "true" };
}

export function stripeProfile(mode, version) {
  if (mode !== "preserve") return stagesStripeCheckout(mode) ? "paused" : "off";
  const bindings = version?.resources?.bindings;
  if (!Array.isArray(bindings)) throw new Error("The active Worker configuration is unavailable");
  const stripe = bindings.filter((item) => item.name === "TOKENCRAFT_STRIPE_CHECKOUT");
  if (!stripe.length) return "off";
  if (stripe.length !== 1 || stripe[0].type !== "plain_text" ||
      !["paused", "off"].includes(stripe[0].text)) {
    throw new Error("The active Worker has an unsupported Stripe checkout setting");
  }
  return stripe[0].text;
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const [, , mode, stripeMode = "off"] = process.argv;
  try {
    if (mode === "active-version") {
      console.log(activeVersion(JSON.parse(readFileSync(0, "utf8"))));
    } else {
      const version = mode === "preserve" || stripeMode === "preserve"
        ? JSON.parse(readFileSync(0, "utf8"))
        : undefined;
      const profile = productionProfile(mode, version);
      const stripe = stripeProfile(stripeMode, version);
      console.log(`TOKENCRAFT_PROVIDER_PILOT=${profile.fal}`);
      console.log(`TOKENCRAFT_ARTCRAFT_INFERENCE=${profile.artcraft}`);
      console.log(`TOKENCRAFT_STRIPE_CHECKOUT=${stripe}`);
    }
  } catch (error) {
    if (error instanceof SyntaxError) console.error("Cloudflare did not return valid release metadata");
    else console.error(error.message);
    process.exitCode = 1;
  }
}
