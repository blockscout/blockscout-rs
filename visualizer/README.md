# Visualizer
A service for generating Unified Modeling Language (UML) class diagrams and storage diagrams for Solidity contracts based on Node.js package
[sol2uml](https://github.com/naddison36/sol2uml).

## Requirements
- Node.js 22 with a globally installed `sol2uml` binary (see [installation guide](https://github.com/naddison36/sol2uml?tab=readme-ov-file#install))

## How to enable
Set the following ENVs on blockscout instance:
- `MICROSERVICE_VISUALIZE_SOL2UML_ENABLED=true`
- `MICROSERVICE_VISUALIZE_SOL2UML_URL={service_url}`

## Envs
Here, we describe variables specific to this service. Variables common to all services can be found [here](../docs/common-envs.md).

[anchor]: <> (anchors.envs.start)

| Variable                                      | Required | Description                                                                                                     | Default value                 |
|-----------------------------------------------|----------|-----------------------------------------------------------------------------------------------------------------|-------------------------------|
| `VISUALIZER__SOL2UML__MAX_CONCURRENT_PROCESSES` |          | Maximum number of sol2uml processes running at the same time. Requests over the limit wait for a free slot.    | number of CPUs available      |
| `VISUALIZER__SOL2UML__TIMEOUT`                  |          | Seconds a request may spend waiting for a slot and running sol2uml. On expiry the process is killed and the request fails with 504. | `30`                          |

[anchor]: <> (anchors.envs.end)

## Result Examples

### UML diagram

![img1](./visualizer-server/tests/samples/uml/large_project_many_methods.svg)

### Storage

![img2](./visualizer-server/tests/samples/storage/large_project_many_methods.svg)

## Usage

The service runs in a Docker container, which creates two images when it is built. One of them is intermediate and can be removed.
Use `docker-compose` to build the service. The service only accepts **POST** requests.

### Generate UML diagram

Request path is `/solidity/uml`, request should contain **JSON** with single key `sources`, value for this key is map with
**relative file path - file content** pairs.

Example:

```json
{
  "sources": {
    "src/test1.sol": "...first contract code..."
    "src/test2.sol": "...second contract code..."
  }
}
```

Service response contains JSON with single key `uml_diagram`, which value is the bytecode of UML diagram in svg format.

### Generate storage diagram

Request path is `/solidity/storage`, request should contain **JSON** with such keys:

- `sources`, value for this key is map with **relative file path - file content** pairs, same as for `/uml`.
- `main_contract`, contains the name of the contract for which the store will be generated.
- `main_contract_filename`, contains the name of file with `main_contract`. Needed for situations when
there is more than one contract with `main_contract` name. **Be careful, at the moment the service may not work correctly
when there are two contracts with the same name in files with the same filename**.

Example:

```json
{
  "sources": {
    "src/test1.sol": "...first contract code with 'Main' contract..."
    "src/test2.sol": "...second contract code..."
  },
  "main_contract": "Main",
  "main_contract_filename": "test1.sol"
}
```

Service response contains JSON with single key `storage`, which value is the bytecode of storage diagram in svg format.

## Testing

For now it is only possible to test service using `cargo test`. For this you need to install [sol2uml](https://github.com/naddison36/sol2uml)
globally on your device:

```
npm install -g sol2uml@2.5.26
```

The version is pinned exactly, and must match the one in `Dockerfile` and `.github/workflows/visualizer.yml`. The tests compare
rendered SVGs byte for byte, so any other version will fail them.

After bumping the pin, regenerate the samples in `visualizer-server/tests/samples` and review the diff:

```
UPDATE_EXPECTED=1 cargo test --test '*' -- --test-threads=1
```

For testing on **Windows** you need to rewrite some code due to the way the service is implemented. Change
[99 line in `src/handlers.rs`](https://github.com/blockscout/blockscout-rs/blob/main/libs/recache/src/handler.rs) with:

```let output = Command::new("cmd").arg("/C").arg("sol2uml").args(args).output().await?;```

`/C` should be replaced with the drive where sol2uml is installed.

## Links
- Demo - https://visualizer.services.blockscout.com
- [Swagger](https://blockscout.github.io/swaggers/services/visualizer/index.html)
- [Packages](https://github.com/blockscout/blockscout-rs/pkgs/container/visualizer)
- [Releases](https://github.com/blockscout/blockscout-rs/releases?q=visualizer&expanded=true)
