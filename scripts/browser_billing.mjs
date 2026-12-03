import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { createRequire } from "node:module";

const [origin, mode] = process.argv.slice(2);
const require = createRequire(import.meta.url);
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || "playwright");
const browser = await chromium.launch({ executablePath: process.env.CHROMIUM_PATH });
try {
  const context = await browser.newContext({ ignoreHTTPSErrors: origin.startsWith("https://") });
  const email = "billing-" + randomUUID() + "@example.test";
  const signup = await context.request.post(origin + "/v1/auth/signup", {
    headers: { Origin: origin },
    data: { email, password: randomUUID(), display_name: "Billing browser fixture" },
  });
  assert.equal(signup.status(), 201);
  const accounts = await (await context.request.get(origin + "/v1/accounts")).json();
  const account = accounts.accounts[0].account_id;
  const page = await context.newPage();
  page.on("pageerror", (error) => console.error("Console page failed:", error.message));
  page.on("requestfailed", (request) => {
    const path = new URL(request.url()).pathname;
    if (path.startsWith("/assets/")) console.error("Console asset failed:", path, request.failure()?.errorText);
  });
  await page.goto(origin + "/dashboard/" + account + "/billing");
  if (mode === "off") {
    try {
      await page.getByRole("heading", { name: "Usage", exact: true }).waitFor();
    } catch (error) {
      console.error("Commerce-off page:", new URL(page.url()).pathname,
        await page.getByRole("heading").allTextContents());
      throw error;
    }
    assert.equal(await page.getByRole("link", { name: "Billing", exact: true }).count(), 0);
    assert.equal(await page.getByRole("heading", { name: "Add credits", exact: true }).count(), 0);
    assert.equal((await context.request.get(origin + "/v1/billing/topups")).status(), 404);
    console.log("PASS the production console served Usage with commerce controls absent");
  } else if (mode === "stripe-paused") {
    await page.getByRole("heading", { name: "Billing", exact: true }).waitFor();
    await page.getByText("New checkouts are paused.", { exact: true }).waitFor();
    await page.getByText("No top-ups yet.", { exact: true }).waitFor();
    assert.equal(await page.getByRole("button", { name: /^\$\d+\.\d{2}$/ }).count(), 0);
    console.log("PASS the Stripe-staged console shows billing history and pauses purchases");
  } else {
    const pack = page.getByRole("button", { name: "$25.00", exact: true });
    await pack.waitFor();
    const topups = (url) => url.pathname === "/v1/billing/topups";
    const processor = page.getByRole("combobox", { name: "Payment processor" });
    assert.deepEqual(await processor.locator("option").allTextContents(), ["Test payment", "Stripe", "Square", "PayPal"]);
    await processor.selectOption("stripe_test");
    await page.getByText("Credit or debit card, Link", { exact: true }).waitFor();
    let stripeIntent;
    await page.route(topups, async (route) => {
      if (route.request().method() !== "POST") return route.continue();
      assert.deepEqual(route.request().postDataJSON(), { amount_cents: 2500, processor: "stripe_test" });
      stripeIntent = route.request().headers()["idempotency-key"];
      return route.abort();
    });
    await pack.click();
    await page.getByRole("alert").getByRole("button", { name: "Retry" }).waitFor();
    await page.unroute(topups);
    await processor.selectOption("fixture");
    await page.route(topups, async (route) => {
      if (route.request().method() !== "POST") return route.continue();
      assert.deepEqual(route.request().postDataJSON(), { amount_cents: 2500, processor: "fixture" });
      assert.notEqual(route.request().headers()["idempotency-key"], stripeIntent);
      assert.equal((await route.fetch()).status(), 200);
      return route.abort();
    });
    await pack.click();
    await page.getByRole("alert").getByRole("button", { name: "Retry" }).waitFor();
    await page.unroute(topups);
    await pack.click();
    await page.waitForURL(/fixture_checkout=true/);
    await page.getByRole("button", { name: "Confirm test payment" }).click();
    await page.getByText("Credited", { exact: true }).waitFor();
    await page.reload();
    await page.getByText("$25.00", { exact: true }).first().waitFor();
    const history = await (await context.request.get(origin + "/v1/billing/topups?account_id=" + account)).json();
    assert.equal(history.topups.length, 1);
    assert.equal(history.topups[0].status, "credited");
    assert.equal(history.topups[0].processor, "fixture");
    const quote = await context.request.post(origin + "/v1/consumer-image/quote?account_id=" + account, {
      headers: { Origin: origin },
      data: {
        input: { model: "consumer_image", workload: { kind: "image", count: 1, aspect_ratio: "1:1" } },
        funding: { provider: "fal", mode: "managed_credits" },
      },
    });
    assert.equal(quote.status(), 200);
    const approved = await quote.json();
    const submitted = await context.request.post(origin + "/v1/consumer-image?account_id=" + account, {
      headers: { Origin: origin, "Idempotency-Key": randomUUID() },
      data: {
        quote_id: approved.id, input: approved.input, funding: { provider: "fal", mode: "managed_credits" },
        prompt: "Browser checkout proof",
      },
    });
    assert.equal(submitted.status(), 202);
    const receipt = await submitted.json();
    await page.waitForFunction(async ({ account, requestId }) => {
      const response = await fetch("/v1/consumer-credits?account_id=" + account + "&request_id=" + requestId);
      return response.ok && (await response.json()).request?.status === "captured";
    }, { account, requestId: receipt.id });
    await page.reload();
    await page.getByText("$24.98", { exact: true }).waitFor();
    const charge = page.getByRole("link", { name: "View request " + receipt.id });
    await charge.waitFor();
    assert.equal(new URL(await charge.getAttribute("href"), origin).searchParams.get("request_id"), receipt.id);
    console.log("PASS browser selected processors, kept their retry keys distinct, recovered a lost fixture response, and displayed the managed debit");

    await page.getByRole("button", { name: "$10.00", exact: true }).click();
    await page.getByRole("button", { name: "Confirm test payment" }).click();
    await page.getByText("$34.98", { exact: true }).waitFor();
    const creditedTopup = page.getByRole("listitem").filter({
      has: page.getByText("$10.00 · Credited", { exact: true }),
    });
    await creditedTopup.getByRole("button", { name: "Refund", exact: true }).click();
    await page.getByText("$10.00 · Refunded", { exact: true }).waitFor();
    await page.getByText("$24.98", { exact: true }).waitFor();
    console.log("PASS the console refunded a test top-up and returned the balance to its pre-purchase amount");
  }
} finally {
  await browser.close();
}
