# Consumer provider connections

In the signed-in console, open **User settings → Connected providers** or follow the **Connect** link next to an eligible model in Playground. Paste your provider API key. After saving, select **Use my provider account**, enter a prompt, and run the model. Your provider bills that account and TokenCraft credits stay untouched.

The console lists connections enabled by the operator for your personal default project. **Key saved** confirms encrypted storage. **Verified by a run** means the gateway observed upstream acceptance using that version. Replacing a key affects new requests. Disconnecting prevents additional provider calls with that key. A provider that already accepted work can still charge your account.

Set `TOKENCRAFT_DISABLE_BYOK_AND_WORKFLOWS=true` to disable new provider-funded requests and new or updated personal, project, and organization provider keys. Existing request receipts and key revocation remain available. To pause only personal BYOK, use the separate admission pause below.

## Enable personal BYOK on a provider binding

Deploy a provider plugin that supports the TokenCraft tenant-key interface. Use an existing connector or your own implementation. For queued media, register the deployed service in `TOKENCRAFT_CONNECTORS`. For chat, register the deployed proxy in `TOKENCRAFT_LOCAL_CHAT_BINDINGS`. The connector must authenticate TokenCraft with a service token and use the pinned customer key for upstream authentication. [Provider connector interface](provider-connectors.md#accept-organization-and-project-keys-for-chat) · [Provider examples](../plugins/providers/README.md)

Add `consumer_byok` to the tenant-key binding when you want to expose it in the personal setup flow. For example, this is a queue binding for a deployed fal connector:

```json
{
  "version": 1,
  "bindings": [{
    "name": "studio-fal",
    "revision": "v1",
    "origin": "https://fal-connector.example.com/",
    "token_env": "TOKENCRAFT_CONNECTOR_TOKEN_FAL",
    "tenant_keys": true,
    "consumer_byok": {
      "name": "Studio fal",
      "key_help_url": "https://fal.ai/docs/documentation/setting-up/authentication#key-permissions"
    }
  }]
}
```

Put the generation offers in the local gateway catalog and set their `local_binding` to `studio-fal`. A chat binding uses its usual `endpoint` and `key_env` fields with the same `consumer_byok` object. The binding's display name and key help link populate Settings and Playground. Its eligible offers supply the models. Operators can configure several connections to the same provider with distinct binding identifiers. Set the service bearer token and `TOKENCRAFT_PROVIDER_CREDENTIAL_KEY` on the appropriate services. Keep the upstream operator key unset on the tenant plugin.

Personal BYOK supports single-prompt chat and text-to-image, video, audio, and 3D generation. Put image-edit offers and ordinary organization/project credential routes on their own bindings. A binding without `consumer_byok` uses the existing operator or organization/project credential workflow. The standard setup starts with its configured connectors. Enabling a new personal provider connection is a deployment configuration change.

## Funding and release

- The scoped quote seals one offer, its binding identity, funding mode, and the pinned provider credential version. Playground selects a provider account by default when it is the available payment option. The request shows the selected provider and estimated provider cost before submission.
- The request stores the funding decision in its durable quote snapshot with the normal credential and binding pins. Provider-account requests record zero TokenCraft credits and omit the managed wallet estimate. Provider usage still contributes to existing project and client budget checks and remains available in request history and usage. The supplier settlement interface excludes provider-account requests.
- A managed image offer requires a positive fixed price. Admission commits the request and its credit hold together using the approved integer USD nano amount. The worker requires that exact hold before sending the job. A durable successful image result posts one charge. Definitive failure or pre-dispatch cancellation releases the hold. The original receipt stays available across pauses and exhausted balances.
- An unresolved provider outcome keeps the hold. When provider evidence is available, reconcile the existing job through the gateway's receipt recovery or administrator recheck. A confirmed result settles the original hold. Cases without conclusive evidence stay reserved and appear in the open-hold report for billing operations. Retain the original request, provider evidence, and credential binding until resolved.
- Before enabling live provider connections, review the exact consumer key arrangement and selected provider offer. Check the upstream billing, terms, key custody, and input handling. Start with a limited cohort and the existing quota, concurrency, and artifact retention settings.
- To roll back new provider-funded work, set `TOKENCRAFT_PAUSE_CONSUMER_BYOK=true` on all API replicas and roll the process configuration. Leave the catalog entry, vault key, and connector bindings available so existing receipts, disconnection, polling, and reconciliation can complete. Enable admissions again by rolling the flag back. Drain the binding before making any incompatible changes to its identity.

## Verify with local fixtures

Build the gateway and admin CLI with the repository's installed toolchain and a migrated disposable compile database. See the [local setup](setup.md#backend). Then run the smoke with the exact binaries from that revision.

```sh
cargo build --locked -p api_gateway -p admin_cli
cargo test --locked -p api_gateway --lib
python3 -B scripts/smoke_consumer_byok.py target/debug/api-gateway target/debug/admin-cli
python3 -B scripts/smoke_provider_credentials.py target/debug/api-gateway target/debug/admin-cli
python3 -B scripts/smoke_connector_recovery.py target/debug/api-gateway target/debug/admin-cli
python3 -B scripts/smoke_workflow_contract.py target/debug/api-gateway target/debug/admin-cli
```

For the desktop and mobile check, build the console with relative API routing and pass the built directory to the same smoke. The browser test uses an existing Playwright installation and Chromium. Set `PLAYWRIGHT_MODULE` to the package path and `CHROMIUM_PATH` to an existing Chromium executable if needed.

```sh
cd frontend
npm run build
cd ..
python3 -B scripts/smoke_consumer_byok.py target/debug/api-gateway target/debug/admin-cli --console frontend/dist
```

The smoke uses disposable PostgreSQL and loopback connectors. It verifies opt-in discovery, connected image and chat requests, scoped keys and revocation, and zero credit changes for BYOK. The browser drops the first BYOK submission receipt at desktop and mobile sizes, then verifies that the console recovers the original request. The fixture also exercises the optional managed journal independently.
