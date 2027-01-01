# Design

## Context

See `proposal.md` for the reasons. These facts shape the approach. Most of them were seen with the real programs, run against stand-ins on one Mac. The others can be read in the code.

- **Names.** The Gateway puts the client's name into the path `/internal/deployments/<name>` as it is. So `?` and `#` cut the name off, `/` and `..` lead to another route, and a line break disappears. The request carries the internal secret.
- **Counting.** The Gateway counts a start under the name from the request, but checks the limit under the name from the answer. For the spellings above, the two are different. A key for a single model doesn't get that far with them. But the Control Plane removes spaces around a provider's ID, and for JavaScript the invisible character U+FEFF is one. For Rust it isn't.
- **Memory.** The Gateway makes an entry for a name before it looks the name up, and never removes it.
- **The header.** The Gateway reads `x-ngpu-provider` as ASCII. A provider named `büro-mac` counts as none, so the request goes to the default provider, which can be a cloud that costs money.
- **Redirects.** `reqwest`, the HTTP library of the Rust programs, follows up to ten redirects. When the server changes, it removes `Authorization`, cookies and a few others, but not `x-api-key`, `X-Auth-Token`, `x-cluster-token` or `x-internal-secret`. `fetch` in Bun and Node keeps `x-cluster-token` in the same way. With status `307`, both repeat the body as well. The AWS library follows no redirect.
- **Who can send one.** Only the server that is asked, or someone in between if the address begins with `http://`. The default addresses of the drivers don't redirect today.
- **The catalog.** Six routes have no check: the lists of providers, models, adapters, deployments and jobs, and the usage. Three programs of ours read them without a login: `ngpu`, the Gateway for `GET /v1/models`, and the benchmark runner. The runner reads the usage only after its last task.
- **`ngpu`.** It has one table of flags for all commands, and tells its parser to accept everything else.
- **Bodies.** The Control Plane takes a body that it can't parse for `{}`, and leaves out fields that it doesn't know. Without `allowedModels` a key is for all models, and without `maxReplicas` a deployment can have two machines. All released versions of `ngpu` and the benchmark runner send only known fields.

## Goals / Non-Goals

**Goals:**

- No spelling of a name gives a client more than the name itself.
- No secret goes to a server that nobody has configured, whatever a server answers.
- A new route of the catalog is closed without anyone having to think of it.
- A typing mistake never gives more access or a higher limit than intended, neither in `ngpu` nor in a request to the Control Plane.
- Inference goes on while the parts are updated one after the other.

**Non-Goals:** see `proposal.md`.

## Decisions

### 1. Encode the name, and compare the answer

The Gateway encodes every character of the name except letters, digits, `-`, `_`, `.` and `~`. It treats the names `.` and `..` as unknown without asking, because URL libraries read them as steps in a path even when they are encoded.

Then it compares. The answer has to be about the model it has asked for and, if the request names a provider, about that provider. Otherwise the model counts as unknown.

Both are needed. The encoding keeps the request on its route. The comparison catches every name that the two sides read differently, such as one with U+FEFF, and also those that a later version of either side brings along.

When a lookup fails, the Gateway removes the entry of that name, unless another request is using it. And it reads `x-ngpu-provider` as UTF-8, and answers with an error if it can't.

_Alternatives:_

- Send the name in the body of a request to a new route. Then a new Gateway wouldn't work with an older Control Plane, and the two sides could still read a name differently.
- Allow only certain characters in names. Models that exist today could stop working.
- Limit the length of names. That slows the growth of the memory, but doesn't end it.

### 2. One rule for redirects, in one place

`crates/provisioner` gets a function that returns a client builder with the rule: follow a redirect only if scheme, host and port stay the same, and at most ten times. Everything else is an error that names the other server. The Gateway, the worker and the local reconciler already depend on this crate, and use the function for all their calls. That includes the Gateway's requests to engines, because these contain prompts.

The error names only the scheme, host and port, because the rest of the address can contain something secret. The Gateway has to log the whole chain of an error for this. Today it logs only the outermost part, which doesn't say why a call has failed.

A stand-in for the other server got no request with any of the statuses `301`, `302`, `303`, `307` and `308`.

_Alternatives:_

- Follow none. If a provider adds a slash to an address and redirects to it, machines could no longer be deleted, and they cost money.
- Switch redirects off in `reqwest`. Then the redirect itself is the answer to a deletion, and the driver would take it for a confirmation.
- Remove the secrets and follow. The rule in `reqwest` can't change headers, and with status `307` the body is secret as well.
- Allow the step from `http://` to `https://` on the same host. By then, the first request has already sent the secret without encryption, and every later one would do so again. The error shows the right address once.

### 3. `ngpu` follows no redirect at all

`fetch` either follows every redirect or hands it over. `ngpu` lets it hand them over, and stops with an error. The routes that it uses don't redirect.

_Alternative:_ follow within the same server, as in decision 2. `ngpu` would have to do that itself, for a case that doesn't occur.

### 4. Thirty seconds for each call to the Control Plane

The lookup of a deployment already has this limit, and the calls about leases have shorter ones. Now it also holds for the check of a key, the two lists, and the report of a request's usage. It is long on purpose: a hosted Control Plane and its database may have to start first.

### 5. One check for everything under `/api/v1`

The Control Plane checks the login in one place, before any route under `/api/v1`, and hands the account on to the route. The checks inside the routes go away. A test asks the app for its registered routes and requests each of them without a login, so it also covers the routes to come.

_Alternative:_ add the check to the six open routes. That is a smaller change, but every new route would again be open until somebody adds the check.

### 6. The Gateway reads its two lists with the internal secret

The Gateway has no account. But it shares the internal secret with the Control Plane, which already gives it far more than these lists, such as the keys of the providers. An older Control Plane ignores the secret on these routes, so the Gateway can be updated first.

_Alternative:_ two new routes under `/internal`. A new Gateway would then list no models with an older Control Plane.

### 7. A stored secret belongs to the address beside it

The configuration file of `ngpu` holds a login, a cluster token and two addresses. A flag or a variable can replace an address. So far the lists sent no login, and this did little harm. Now `ngpu models list --control-plane-url <another address>` would hand the login over.

So `ngpu` compares scheme, host and port of the address in use with those in the file, and leaves the stored secret out if they differ. A secret from a flag or a variable goes to the address in use, because the operator has just chosen both. When `ngpu login` stores a new Gateway address, it doesn't take the old cluster token along.

_Alternative:_ a file with one login for each address. People with several installations would like it, but they can already use one file for each, with `--config` or `NGPU_CONFIG_PATH`.

### 8. The benchmark runner takes the login of `ngpu`

Where sign-up is open, the runner creates an account and reads with its login. Where it is closed, the runner needs `--api-key`, and from now on a login too, because an API key can't read the catalog. It looks at `--token`, then `NGPU_TOKEN`, then the file of `ngpu`, with the rule from decision 7. After `ngpu login`, nothing changes for the person who runs it. The rule stays in one place, in the file with which `ngpu` reads its configuration, and the runner imports it.

Before the first task, the runner reads the model's settings and one line of the usage. So a missing login shows at once, and not after hours of work.

_Alternative:_ only `--token` and `NGPU_TOKEN`. An earlier change kept the runner away from the file of `ngpu`, because that would have saved a single command. Now every run would need a login that somebody has copied out of that file.

### 9. A table of flags for each command

Each command gets a table with its flags and the kind of each value: text, list, number, whole number or switch. The command line is checked against it before anything else happens. The types in the code follow from the table, so a command can't read a flag that it hasn't declared.

A flag has no value if nothing follows, or if the next word is itself a flag of `ngpu`. Any other word is a value, even with a dash at the beginning, because passwords can have one. `--extra-arg` takes every word, because it is meant for the engine's flags. If a flag appears twice, the last one counts, as today, and every `--extra-arg` counts.

_Alternative:_ the strict mode of Node's parser. It refuses a value with a dash at the beginning unless it is written as `--password=-abc`.

### 10. Control characters are replaced in each value

The lists separate their columns with tabs. So `ngpu` cleans each value before it puts the line together, and not the finished line. The function for it exists, and `ngpu fleet` uses it for rented machines and failed attempts. Now all lists, messages and errors use it. The output of `--json` stays as it is, because programs read it.

### 11. The Control Plane refuses what it doesn't understand

One check in front of all routes under `/api/v1` refuses a body that isn't JSON. Each route then refuses the fields that it doesn't know, also those inside another object. A test sends both to every registered route, so it also covers the routes to come.

An empty body isn't JSON, so it is refused as well. Whoever wants a key with all defaults sends `{}`.

This also helps with later updates. Today, an older Control Plane drops a field that only a newer `ngpu` knows, as it does with `fallbackInstanceTypes`. From now on, it answers with an error that names the field.

The routes under `/internal` still ignore unknown fields. Only the Gateway calls them, and it is updated first, so it may send a field that the Control Plane doesn't know yet.

_Alternatives:_

- Refuse only a key without `allowedModels`. Then a mistake in a limit stays silent, and every script that relies on the default stops working.
- Leave the field out as today, and say so in the answer. A script doesn't read that, and the key exists already.

## Risks / Trade-offs

- **In the wrong order, an update shows errors.** With an updated Control Plane, every list of an older `ngpu` fails with status `401`, and an older Gateway answers `GET /v1/models` with an empty list. Inference goes on. → The release notes begin with the order.
- **An address that works today can be refused,** if it redirects to `https://` or to another name. → The error names the server to use. The release notes say how to find such an address before the update.
- **A server in front of a hosted Control Plane can change an encoded slash.** Then a model with a slash in its name stays unknown there, as it is today. This was tested only with the standalone server. → The comparison makes sure that nothing else starts instead.
- **Scripts that read the catalog without a login stop working.** → They can use `ngpu … --json`, or send a login as the bearer token.
- **A login ends after seven days without use.** Until now, that didn't matter for lists. → Using it extends it, and `ngpu` says when it has ended and what to do.
- **A script with a mistake that had no effect so far stops working.** → The error names the flag or the field. A test checks every `ngpu` command in the guides against the new tables.
- **This text describes gaps that released versions have.** → It is published only together with the fixes, and a release follows soon.

## Migration Plan

1. Look for addresses that redirect: `CONTROL_PLANE_URL`, `GATEWAY_PUBLIC_CONTROL_URL`, `GATEWAY_CONTROL_URL`, the two that `ngpu config` shows, and the endpoints in `ngpu providers list --json`. `curl -sI <address>` prints a line with `location:` if one does. Use the server in that line.
2. Update the Gateway and the workers. They work with the older Control Plane.
3. Update `ngpu` and the benchmark runner. They do too.
4. Update the Control Plane. On Vercel and Cloudflare, it needs `AUTO_BOOTSTRAP_SCHEMA=1` for its first request, because the same release adds a column to the database. Without it, every lookup of a deployment fails with status `500`.

This order was tried with the programs of 0.1.0 and with those of 0.2.0, also backwards: after every step, requests to a Mac and to a rented machine, all lists and the benchmark runner worked. 0.1.0 differs in one point: its Control Plane refuses the record of a rented machine until the worker has connected, so a Gateway that crashes before that loses the machine. Whoever comes from 0.1.0 should do all steps in one go.

The same release brings several instance types for one deployment, and the plan for that change begins with the Control Plane. The order here works for both: a new Gateway takes a deployment without the list as one with a single type. But an older Control Plane drops the list without a word, so `--fallback-instance-types` has to wait until step 4 is done.

To go back, install the earlier versions in the opposite order. They work with the database as it is then.
