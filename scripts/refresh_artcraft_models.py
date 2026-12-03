#!/usr/bin/env python3
"""Refresh the public ArtCraft inventory and published price observations."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
from decimal import Decimal
import json
from pathlib import Path
import re
import sys
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

ROOT = Path(__file__).resolve().parents[1]
API = "https://api.storyteller.ai/v1/omni_gen"
KINDS = ("image", "video", "audio", "mesh", "splat")
PROMPT = "A blue sphere on a plain background"
MAX_RESPONSE_BYTES = 5 * 1024 * 1024


def fetch(url, body=None):
    headers = {"User-Agent": "TokenCraft catalog refresh"}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    with urlopen(Request(url, data=data, headers=headers), timeout=20) as response:
        if not response.url.startswith("https://"):
            raise ValueError("Unexpected non-HTTPS response")
        content = response.read(MAX_RESPONSE_BYTES + 1)
    if len(content) > MAX_RESPONSE_BYTES:
        raise ValueError("Pricing response exceeded the size limit")
    return content.decode()


def estimate_input(kind, variant):
    body = {"model": variant["model"], "prompt": PROMPT}
    for source, target in (
        ("aspect_ratio_default", "aspect_ratio"),
        ("resolution_default", "resolution"),
        ("default_quality", "quality"),
        ("duration_seconds_default", "duration_seconds"),
    ):
        if source in variant:
            body[target] = variant[source]
    if kind in ("image", "video"):
        body[f"{kind}_batch_count"] = 1
    return body


def artcraft_estimate(kind, variant):
    url = f"{API}/cost/{kind}"
    body = estimate_input(kind, variant)
    try:
        result = json.loads(fetch(url, body))
    except HTTPError as error:
        if error.code not in (400, 403, 404, 422):
            raise
    else:
        cents = result.get("cost_in_usd_cents")
        credits = result.get("cost_in_credits")
        if result.get("success") is True and result.get("is_free") is True:
            return {"source_url": url, "request": body, "status": "free_on_artcraft"}
        if result.get("success") is True and type(cents) is int and cents >= 0:
            return {
                "source_url": url,
                "request": body,
                "usd_cents_per_request": cents,
                "credits_per_request": credits,
            }
    return {"source_url": url, "request": body, "status": "estimate_unavailable_for_preset"}


def rate(amount, unit, terms=None):
    value = Decimal(amount) * 1_000_000_000
    if not value.is_finite() or value < 0 or value != value.to_integral_value():
        raise ValueError("Unsupported supplier rate")
    result = {"usd_nanos": int(value), "unit": unit}
    if terms:
        result["terms"] = terms
    return result


def fal_rates(endpoint):
    url = f"https://fal.ai/models/{endpoint}"
    try:
        page = fetch(url).replace(r'\"', '"')
    except HTTPError as error:
        if error.code == 404:
            return {"source_url": url, "status": "model_page_unavailable", "rates": []}
        raise
    pattern = (
        rf'"publicEndpointBilling":{{"endpoint":"{re.escape(endpoint)}","billing_unit":'
        r'"([^"<>]{1,60})","price":([0-9]+(?:\.[0-9]+)?)(?=[,}])'
    )
    observations = sorted(set(re.findall(pattern, page)))
    rates = [rate(price, unit, "Public base rate. See the model page for pricing tiers.")
             for unit, price in observations]
    return {"source_url": url, "rates": rates}


def kinovi_rates(endpoint, model_index):
    url = f"https://kinovi.ai/docs/models/{endpoint}"
    if endpoint in {"seedance-20", "seedance2-5", "seedance2-fast", "seedance2.0-mini"}:
        document = fetch(url + ".md")
        pricing = document.split("## Pricing\n", 1)[-1].split("\n## ", 1)[0]
        rows = re.findall(r"^\| \*\*(per second[^*]*)\*\* \| (.*)", pricing, re.MULTILINE)
        heading = re.search(r"^\| \| ([^\n]+)", pricing, re.MULTILINE)
        if rows and heading:
            resolutions = [cell.strip() for cell in heading[1].split("|") if cell.strip()]
            rates = []
            for terms, row in rows:
                prices = re.findall(r"\$([0-9.]+)", row)
                for resolution, amount in zip(resolutions, prices, strict=True):
                    rates.append(rate(amount, "second", f"{resolution}, {terms}"))
            return {"source_url": url, "rates": rates}
    match = re.search(rf"\({re.escape(url)}\)[^\n]*\$([0-9.]+) / (s|image|4 images) \|", model_index)
    if not match:
        return {"source_url": url, "rates": []}
    unit = {"s": "second", "image": "image", "4 images": "4-image batch"}[match[2]]
    return {"source_url": url, "rates": [rate(match[1], unit, "Starting published rate")]}


def xai_rates(endpoint, document):
    url = "https://docs.x.ai/developers/pricing"
    match = re.search(rf"^\| {re.escape(endpoint)} \| \$([0-9.]+) / sec \|", document, re.MULTILINE)
    return {"source_url": url, "rates": [rate(match[1], "second", "Starting output rate")] if match else []}


def world_labs_rates(endpoint, document):
    url = "https://docs.worldlabs.ai/api/pricing"
    conversion = re.search(r"per ([\d,]+) credits", document)
    if endpoint in ("marble-1.0", "marble-1.1"):
        cost = re.search(r"world generation\*\* usage event is billed at \*\*([\d,]+) credits", document)
    elif endpoint == "marble-1.0-draft":
        cost = re.search(r"Draft world generation.*?billed at \*\*([\d,]+) credits", document)
    else:
        cost = re.search(r"always includes.*?billed at \*\*([\d,]+) credits", document)
    rates = []
    if conversion and cost:
        usd = Decimal(cost[1].replace(",", "")) / Decimal(conversion[1].replace(",", ""))
        rates.append(rate(usd, "world generation", "Base generation only. Additional events may apply."))
    return {"source_url": url, "rates": rates}


def supplier_price(mapping, documents):
    provider = mapping["provider"]
    endpoint = mapping.get("endpoint")
    if provider == "fal":
        return fal_rates(endpoint)
    if provider == "xai":
        return xai_rates(endpoint, documents[provider])
    if provider == "world_labs":
        return world_labs_rates(endpoint, documents[provider])
    if endpoint:
        return kinovi_rates(endpoint, documents["kinovi_web"])
    return {"source_url": "https://kinovi.ai/docs/models", "rates": [],
            "status": "matching_public_api_price_unverified"}


def snapshot(suppliers):
    revisions = suppliers["artcraft_backend_revision"]
    mappings = suppliers["models"]
    models = {}
    with ThreadPoolExecutor(max_workers=8) as pool:
        for kind, listing in zip(KINDS, pool.map(
            lambda kind: json.loads(fetch(f"{API}/models/{kind}")), KINDS,
        ), strict=True):
            if listing.get("success") is not True or not listing["models"]:
                raise ValueError(f"Invalid ArtCraft {kind} discovery response")
            for variant in listing["models"]:
                model = variant["model"]
                existing = models.setdefault(model, {"id": model, "kind": kind, "name": variant["full_name"],
                                                      "creator": variant["model_creator"], "variants": []})
                if (kind, variant["full_name"]) != (existing["kind"], existing["name"]):
                    raise ValueError(f"Inconsistent ArtCraft model identity: {model}")
                existing["variants"].append(variant)
        if models.keys() != mappings.keys():
            raise ValueError(f"Review backend supplier routes for model changes: {sorted(models.keys() ^ mappings.keys())}")

        documents = dict(zip(("kinovi_web", "xai", "world_labs"), pool.map(fetch, (
            "https://kinovi.ai/docs/models.md",
            "https://docs.x.ai/developers/pricing.md",
            "https://docs.worldlabs.ai/api/pricing.md",
        )), strict=True))
        jobs = {}
        for model, entry in models.items():
            jobs[model] = (
                pool.submit(supplier_price, mappings[model], documents),
                [pool.submit(artcraft_estimate, entry["kind"], variant) for variant in entry["variants"]],
            )
        for model, entry in models.items():
            price, estimates = jobs[model]
            entry["supplier"] = {**mappings[model], **price.result()}
            entry["artcraft_estimates"] = [estimate.result() for estimate in estimates]
    return {
        "version": 1,
        "observed_at": datetime.now(timezone.utc).replace(microsecond=0).isoformat().replace("+00:00", "Z"),
        "artcraft_backend_revision": revisions,
        "models": list(models.values()),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    suppliers = json.loads((ROOT / "catalog/artcraft-suppliers.json").read_text())
    try:
        output = json.dumps(snapshot(suppliers), indent=2, ensure_ascii=False) + "\n"
    except (URLError, TimeoutError, ValueError) as error:
        parser.exit(1, f"ArtCraft catalog refresh failed: {error}\n")
    if args.output:
        temporary = args.output.with_suffix(".next")
        temporary.write_text(output, encoding="utf-8")
        temporary.replace(args.output)
    else:
        sys.stdout.write(output)


if __name__ == "__main__":
    main()
