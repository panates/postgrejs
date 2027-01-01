# Changelog

<!-- rman:documented-up-to 320f325c5f4b782beffcbaedbcfdd7cf21f8f82e -->

## gateway-v1.1.0 (2027-01-01)

### ✨ Features

- **gateway:** support PostgreSQL 19 in the validator module and extension (00ee80d)

### 🧹 Chores

- **deps:** update rman, postgres, tokio, hyper-util and serde_json (cd1b6d6)

---

## gateway-v1.0.1 (2026-12-26)

### 🧹 Chores

- **deps:** upgrade the @panates configs to 3.x, rman to 2.51.0 and patch releases (1d1f5f0)

---

## gateway-v1.0.0 (2026-12-07)

### ✨ Features

- **gateway:** add the Rust workspace and a plain ws:// relay (1b79e15)
- **gateway:** serve wss:// and check the Origin of each handshake (75b7ca1)
- **gateway:** read the startup and split the server's messages (ca33478)
- **gateway:** sessions and tokens in the proxy's memory (c1cb17d)
- **gateway:** keep sessions in a state database shared by the proxies (62b7d4c)
- **gateway:** end the sessions of roles locked in PostgreSQL (836fcdb)
- **gateway:** read every option from a PGGATEWAY_* variable (76bbd7b)
- **gateway:** read a configuration file, route by database, reload on SIGHUP (d6829fa)
- **gateway:** add the tunnel protocol crate (b3ebab3)
- **gateway:** accept agents' tunnels and route logins through them (215c316)
- **gateway:** add postgrejs-agent, which dials the proxy and relays to its server (8024907)
- **gateway:** let an agent keep a tunnel to every proxy (a5375ca)
- **gateway:** refuse passwordless logins, follow failovers, check roles through agents (3d91d3d)
- **gateway:** release postgrejs-agent beside the proxy (d87474a)
- **gateway:** let the agent take token logins through a second route (f945179)
- **gateway:** log a token in through the agent without the password (0970729)
- **gateway:** add the PostgreSQL 18 OAuth validator module (d2cfb1a)
- **gateway:** release the validator module and document token logins (73c569f)
- **gateway:** run the agent as a background worker inside PostgreSQL (20dfcc2)
- **gateway:** keep the extension's tickets in shared memory (fa8070f)
- **gateway:** release the agent extension and document it (1f16e32)
- **gateway:** use TLS for the gateway's own PostgreSQL connections (06a1f86)
- **gateway:** pick up renewed certificates and limit connections (4478179)
- **gateway:** count roles per server and trust named load balancers (a642d65)
- **gateway:** bind SCRAM to the server's certificate (8fba87f)
- **gateway:** serve metrics and health checks (d5b9c50)
- **gateway:** publish container images of the proxy and the agent (1a4849b)
- **gateway:** install the binaries and their systemd services (3b7af5a)
- **gateway:** give the Windows executables version info, a manifest and an icon (95ce2c3)
- **gateway:** give postgrejs-agent.exe an icon (32f94d8)
- **gateway:** log in with an access token the proxy made (3ae0046)
- **gateway:** log in with an identity provider's token (5a03239)
- **gateway:** refuse an access token's login as a privileged role (edf5330)
- **gateway:** install the newest gateway-v* release (5668f78)
- **gateway:** cap the connections the proxy holds open (e816c1e)
- **gateway:** probe idle client sockets with TCP keepalive (43bacc4)
- **gateway:** run the proxy and the agent as Windows services (293b397)

### 🐛 Bug Fixes

- **gateway:** accept a reset validator socket in the agent's test on Linux (6281ec8)
- **gateway:** install the Kerberos headers the validator module needs (f8dd9dd)
- **gateway:** name the extension's settings in its errors (5a91771)
- **gateway:** let the extension's validator load without the preload (fb8a22e)
- **gateway:** give a login that names no role its session's role (0757803)
- **gateway:** refuse a cleartext or MD5 password request through an agent (61d066b)
- **gateway:** drop a connection that sends no request in time (1b456cf)
- **gateway:** end the sessions a proxy missed the revocation of (7b771ad)
- **gateway:** have the validator module check who answers at the socket (66366eb)
- **gateway:** keep a tunnel flowing past a stream the agent stops reading (e9992f7)

### 🔧 Refactoring

- **gateway:** let the agent run without a process of its own (8856b3f)

### 📚 Documentation

- **gateway:** mark the browser phase done and record what shipped (4b4bc5d)
- **gateway:** decide how phase 3 does sessions and tokens (fb011d0)
- **gateway:** design the configuration file (0a5c2a6)
- **gateway:** design phase 4, the agent and its tunnel (0300fea)
- **gateway:** design phase 5, logging in with the token (5c79837)
- **gateway:** design phase 6, the agent inside PostgreSQL (4317531)
- **gateway:** keep the product's name (9c47930)
- **gateway:** split the gateway's guide out of BROWSER.md (525746f)
- **gateway:** design phase 7, logging in with an access token (8e20ad8)
- **gateway:** describe logging in with an access token (1d9dc84)
- **gateway:** fix three rustdoc warnings and build the docs in lint (2f85261)
- **gateway:** access tokens arrive in the gateway's 1.0.0 (7bcaf5c)
- **gateway:** fold the phase pages into the decision record (4d5f1a1)
- leave the user's guides to the documentation site (bf77494)
- **gateway:** link the SCRAM advice to the agents guide (f8630e3)

### 🧪 Tests

- **gateway:** run the suite with token logins through the validator (9f87d75)
- **gateway:** run the suite through the extension's worker (6b2b49b)
- **gateway:** run the token and access suites in a container (fbffdbb)
- **gateway:** read back the keepalive timings only where socket2 can (5e38cd5)
- **gateway:** keep the SIGHUP access token test's helpers to Unix (4f0a46c)

### 📦 Build System

- **gateway:** version the gateway on a line of its own (0d0cb3c)
- **gateway:** update hyper to 1.13.1 and rcgen to 0.14.12 (27037d2)

### 🤖 Continuous Integration

- **gateway:** build and attach a gateway release from its own tag (def6e09)
- **gateway:** push the container images to Docker Hub (1a040f3)

### 🧹 Chores

- **deps:** update @swc/core and rcgen to latest patches (ffee9af)
- **deps:** require libc 0.2.191 in the gateway extension (7be2203)
- **gateway:** upgrade serde_json to 1.0.156 (0dd0d85)
- **deps:** upgrade rman to 2.48.0 and serde_json to 1.0.157 (d9c761a)
- **deps:** take the Cargo scripts from @panates/rman-preset 2.3.1 (8f53fa1)
