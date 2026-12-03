import { expect, test, type Page } from "@playwright/test";

const returnTo = "/connect?mode=agent#keys";
const redirectQuery = new URLSearchParams({ redirect_to: returnTo });
const authorizationUrl = "https://auth.craft.test/realms/artcraft/protocol/openid-connect/auth"
  + "?state=fixture-state&nonce=fixture-nonce&code_challenge=fixture-challenge&code_challenge_method=S256";

async function mockIdentity(page: Page, enabled = true) {
  const starts: unknown[] = [];
  await page.route("**/v1/auth/me", route => route.fulfill({ status: 401, json: {} }));
  await page.route("**/v1/auth/craft", route => route.fulfill({ json: { enabled } }));
  await page.route("**/v1/auth/craft/start", route => {
    starts.push(route.request().postDataJSON());
    return enabled ? route.fulfill({ json: { authorization_url: authorizationUrl } })
      : route.fulfill({ status: 503, json: {} });
  });
  await page.route("https://auth.craft.test/**", route => route.fulfill({ body: "Craft sign-in" }));
  return starts;
}

async function expectHandoff(page: Page, starts: unknown[], prompt?: "login" | "create") {
  const expected = new URL(authorizationUrl);
  if (prompt) expected.searchParams.set("prompt", prompt);
  await expect(page).toHaveURL(expected.href);
  expect(starts).toEqual([{ return_to: returnTo, link: false }]);
}

for (const entry of ["/login", "/signup"]) {
  test(`${entry} takes the visitor directly to shared sign-in`, async ({ page }) => {
    const starts = await mockIdentity(page);
    const availability: string[] = [];
    page.on("request", request => {
      if (new URL(request.url()).pathname === "/v1/auth/craft") availability.push(request.url());
    });
    await page.goto(`${entry}?${redirectQuery}`);
    await expectHandoff(page, starts);
    expect(availability).toEqual([]);
  });
}

test("a slow handoff does not show an interstitial", async ({ page }) => {
  const starts = await mockIdentity(page);
  const { promise: release, resolve } = Promise.withResolvers<void>();
  await page.route("**/v1/auth/craft/start", async route => {
    await release;
    await route.fallback();
  });
  const request = page.waitForRequest("**/v1/auth/craft/start");
  await page.goto(`/login?${redirectQuery}`);
  await request;
  try {
    await expect(page.getByRole("heading", { name: "Sign in to TokenCraft" })).toHaveCount(0);
    await expect(page.getByText("Opening ArtCraft ID", { exact: false })).toHaveCount(0);
  } finally {
    resolve();
  }
  await expectHandoff(page, starts);
});

test("Back from shared sign-in returns to the page that opened it", async ({ page }) => {
  const starts = await mockIdentity(page);
  await page.goto("/");
  await page.getByRole("link", { name: "Sign in", exact: true }).click();
  await expect(page).toHaveURL(authorizationUrl);
  expect(starts).toEqual([{ return_to: "/connect", link: false }]);

  await page.goBack();
  await expect(page.getByRole("link", { name: "Sign in", exact: true })).toBeVisible();
  await expect(page).toHaveURL("/");
});

for (const { button, prompt } of [
  { button: "Try another sign-in method", prompt: "login" },
  { button: "Register a Craft account", prompt: "create" },
] as const) {
  test(`a cancelled sign-in waits for ${button}`, async ({ page }) => {
    const starts = await mockIdentity(page);
    await page.goto(`/login?artcraft=cancelled&${redirectQuery}`);
    await expect(page.getByRole("alert")).toContainText("ArtCraft ID sign-in was cancelled.");
    expect(starts).toEqual([]);

    await page.getByRole("button", { name: button }).click();
    await expectHandoff(page, starts, prompt);
  });
}

test("a matching original TokenCraft account reaches its recovery form", async ({ page }) => {
  const starts = await mockIdentity(page);
  await page.goto(`/login?artcraft=link_required&${redirectQuery}`);
  await expect(page.getByRole("alert")).toContainText("Sign in with your existing TokenCraft method");
  await expect(page.getByLabel("Password", { exact: true })).toBeVisible();
  expect(starts).toEqual([]);
});

test("the local signup form stays available when shared sign-in is disabled", async ({ page }) => {
  const starts = await mockIdentity(page, false);
  await page.goto(`/signup?${redirectQuery}`);
  await expect(page.getByLabel("Password", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Create account" })).toBeVisible();
  expect(starts).toEqual([{ return_to: returnTo, link: false }]);
});

test("an unverified ArtCraft user reaches onboarding and can start email verification", async ({ page }) => {
  const starts = await mockIdentity(page);
  const email = "new-craft@example.test";
  await page.route("**/v1/auth/me", route => route.fulfill({
    json: {
      session_id: "session-fixture",
      user: { id: "user-fixture", email, display_name: null, email_verified: false, is_staff: false, has_password: false },
      sso_providers: ["artcraft"],
    },
  }));
  await page.route("**/v1/accounts", route => route.fulfill({ json: { accounts: [] } }));

  await page.goto(returnTo);
  await expect(page.getByRole("heading", { name: "Get your API key" })).toBeVisible();
  await expect(page.getByText(`Confirm ${email}.`)).toBeVisible();
  await page.getByRole("button", { name: "Verify with ArtCraft ID" }).click();
  await expect(page).toHaveURL(authorizationUrl);
  expect(starts).toEqual([{ return_to: returnTo, link: false, verify_email: true }]);
});
