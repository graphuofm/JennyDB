# Examples

- [`mcp-config.json`](mcp-config.json): the entry that gives an agent the JennyDB
  tools, for any MCP client. The agent then needs no further instructions: the server
  describes the workflow itself.
- [`proof_search.py`](proof_search.py): several agents prove a theorem together with
  the Python SDK. They claim lemmas, work on their own branches, cite what they used,
  and a reviewer merges their work into `main` through a gate. Needs an initialized
  database and a role that may merge into `main`:

  ```sh
  export JENNYDB_URL='postgresql://...'
  jennydb init
  python examples/proof_search.py
  ```
