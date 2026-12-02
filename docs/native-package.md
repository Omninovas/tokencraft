<!-- The packager installs this file at the root of the archive. -->

# TokenCraft native package

TokenCraft routes requests across AI providers and records the quotes, execution history, and usage for each project. This archive contains the launcher, gateway, migration tool, and a synthetic image connector.

## Run the demo

Install the PostgreSQL 17 server tools and put their bin directory or `pg_config` on `PATH`. From the extracted package directory, start TokenCraft.

```sh
./bin/tokencraft doctor --fixture
./bin/tokencraft dev --fixture
```

In a second terminal, verify the release and submit a synthetic image. The walkthrough uses Bash, curl, jq, and OpenSSL. It creates a fixture project in the local database and prints the paths to a verified PNG and trace.

```sh
export TOKENCRAFT_EXPECTED_REVISION="$(jq -r '.source_revision // empty' VERSION.json)"
bash examples/connector/quickstart.sh
```

The demo starts a private PostgreSQL database and stores its data and encryption keys in `.tokencraft-fixture/`. Stop it with Ctrl+C. Use `--state-dir` to choose a location or reopen the same state. [First-image quickstart](docs/quickstart.md) · [Back up and restore dev state](docs/setup.md#back-up-and-restore-dev-state)

The launcher uses and verifies the gateway beside it even when you invoke it from a source checkout. Pass `--gateway-bin` to select an explicit executable.

If this archive includes a `console/` directory, start the launcher with `./bin/tokencraft dev --fixture --console-dir ./console` and open the localhost URL printed by the launcher.

## Configure your gateway

From the package directory, run `export PATH="$PWD/bin:$PATH"` before following guides that invoke TokenCraft commands by name.

- [Run a reviewed catalog with your own models and bindings](docs/setup.md#start-with-a-reviewed-catalog)
- [Receive and verify signed webhooks locally](docs/setup.md#receive-a-signed-webhook-locally)
- [Attach the packaged workflow tool runner](docs/setup.md#attach-a-workflow-tool-to-the-native-gateway)
- [Compare provider prices in the ArtCraft reference catalog](catalog/artcraft-v1.json)
- [Browse the supported compute plugins](plugins/providers/compute/README.md)
- [Run fal, Kinovi, or OpenRouter](plugins/providers/inference/README.md)
- [Preview and validate provider mappings with the bundled CLI](docs/provider-mapping.md#try-the-example)
- [Deploy, check migrations, and roll out changes](docs/deployment.md)

## Develop and operate

- [Follow a request from quote to delivery](docs/api-schema.md)
- [Read the OpenAPI contract](contracts/openapi.json) and [connector primitives](contracts/connector-primitives.json)
- [Browse the documentation](docs/README.md) and [interactive backend design](frontend/public/design/index.html)
- [Inspect the Operations console](deploy/monitoring/README.md)
- [Report a security issue](SECURITY.md)
- [Get SDK and gateway source](https://github.com/storytold/tokencraft)
