# Apps & deployments

An **app** is a Node.js project from a Git repository, deployed on one host and run as a systemd
service. Create one from a host page: **New app**.

## Importing an existing app

An app already running on a host outside NextPane (PM2, a systemd service, or a Git checkout in
`/var/www`, `/srv`, `/opt` or a home folder) can be taken over: host page › **Find existing apps**.

The agent lists what it finds: folder, Git remote, branch, port, start command, package manager,
framework and whether it runs. **Import…** opens the usual app form pre-filled. Optionally the app's
environment variables are imported too: those of the PM2 process or systemd unit, plus its `.env`
file (the process wins). Their values never go through the browser: the panel asks the agent for them
again when you confirm, and stores them encrypted like any other variable.

NextPane deploys from Git, so a folder without a remote needs a repository URL. The old process is left
alone: stop it (the dialog shows the command, e.g. `pm2 delete shop && pm2 save` or
`systemctl disable --now legacy-api.service`), then deploy. Data the app writes in its folder (uploads,
SQLite) must be copied to the new app's persistent paths by hand.

## Settings

| Field | Default | Notes |
|---|---|---|
| Name | — | 1–24 chars, `a-z 0-9 -`. Used for the unit (`nextpane-app-<name>`) and folders. Cannot change later. |
| Git repository | — | Any URL `git` understands: `https://…`, `git@host:org/repo.git`, `ssh://…`. |
| Branch | `main` | Deployed branch, also used to filter webhooks. |
| Port | `3000` | Exported to the app as `PORT`. Two apps of the same host cannot use the same port. |
| Install command | auto | See *Build pipeline*. |
| Build command | auto | See *Build pipeline*. |
| Start command | auto | `<pm> start` when `package.json` has a `start` script, else the framework's server (see *Frameworks*). Run with `/bin/sh -c`, so `node server.js`, `npx next start -p $PORT`… work. |
| CPU limit | none | systemd `CPUQuota`, in % of one core (`150` = 1.5 cores). |
| Memory limit | none | systemd `MemoryMax`, in MB. Exceeding it gets the app OOM-killed and restarted. |
| Release command | none | Runs after the build, before the new release starts (see *Build pipeline*). |
| Cache paths | `.next/cache` | Paths relative to the release, wiped by **Clear cache**. |
| Persistent paths | none | Paths relative to the release kept across deploys (see *Persistent paths*). |
| Block deploys on | never | Audit gate: fail the deploy when a dependency has a known vulnerability of this severity or worse (see *Dependency security*). |
| Auto-deploy | on | Deploy every new commit of the branch. |

Saving the settings rewrites the unit and restarts the app if it is running.

## Build pipeline

A deployment runs on the host, step by step, and its full log is kept in the panel:

1. **Fetch**: `git fetch` into a bare mirror (`apps/<app>/repo.git`), as the `nextpane` user.
2. **Checkout** the commit into a new release folder `apps/<app>/releases/<time>-<sha>`, then link
   the persistent paths into it.
3. **Install** dependencies. Auto-detected from the lockfile:

   | Lockfile | Install | Build | Start |
   |---|---|---|---|
   | `pnpm-lock.yaml` | `pnpm install --frozen-lockfile` | `pnpm run build` | `pnpm start` |
   | `yarn.lock` | `yarn install --frozen-lockfile` | `yarn run build` | `yarn start` |
   | `bun.lock` / `bun.lockb` | `bun install --frozen-lockfile` | `bun run build` | `bun start` |
   | `package-lock.json` | `npm ci` | `npm run build` | `npm start` |
   | none | `npm install` | `npm run build` | `npm start` |

   The build step only runs when `package.json` has a `build` script (or a build command is set).
   The start column applies when `package.json` has a `start` script; otherwise see *Frameworks*.
4. **Build**. Install and build run in a transient systemd unit (`nextpane-build-<app>`) as
   `nextpane`, **with the app's environment variables and resource limits**.
   systemd writes the step's output to `/run/nextpane-agent/<app>.log`, copied into the deployment log.

   If systemd cannot start a build step because it is reloading (typically while a package update
   finishes), the step is retried up to 3 times. The first check for new commits happens one poll
   interval after the agent connects.
5. **Release command** (optional, e.g. `npx prisma migrate deploy`): runs in the new release like
   the build, while the previous release still serves traffic. If it fails, the deploy stops there.
   Write migrations that the previous version can live with for those few seconds.
6. **Switch**: the `current` symlink atomically points to the new release, the unit is (re)written and
   the app restarted.
7. **Cleanup**: only the 3 newest releases are kept. Firewall rules are re-applied.

If any step fails, the previous release keeps running untouched.

The running service is `nextpane-app-<app>.service`: `User=nextpane`, `NODE_ENV=production`,
`Restart=on-failure`, `NoNewPrivileges`, `ProtectSystem=full`, `PrivateTmp`.

## Frameworks

The framework is detected from the `package.json` dependencies, logged in the deployment
(`detected Next.js`) and shown as a badge on the app. When there is no `start` script, NextPane starts
the app with the framework's own server, listening on every interface on `PORT`:

| Framework | Default start (no `start` script) |
|---|---|
| Next.js | `next start` |
| Nuxt | `node .output/server/index.mjs` |
| SvelteKit (adapter-node) | `node build` |
| Astro | `astro preview --host 0.0.0.0 --port $PORT` |
| Gatsby | `gatsby serve -H 0.0.0.0 -p $PORT` |
| NestJS | `node dist/main` |
| Vite (Vue, React, Svelte, Solid) | `vite preview --host 0.0.0.0 --port $PORT --strictPort` |

Remix, React Router, Angular, Express, Fastify and Hono are detected (badge) but use their `start`
script. Set a start command to override any default.

The app is reachable at `http://<host IP>:<port>`, shown as a link on the app page. The host IP is the
address the agent uses to reach the panel. Open the port in the app's *Firewall* tab if needed.

## Private repositories

NextPane has **one deploy key** for every app on every host, added once to your Git account:

1. *Settings › Deploy key*: copy the public key (generated the first time the page opens).
2. Add it once to your Git account: GitHub *Settings › SSH and GPG keys*, GitLab *Preferences › SSH
   Keys*, Gitea/Forgejo *Settings › SSH / GPG Keys*. Several providers: add it to each.
3. Use SSH clone URLs (`git@github.com:org/repo.git`). Nothing else to do per app or per host.

The panel keeps the private key encrypted and sends it to the agents
(`/var/lib/nextpane/.ssh/nextpane_git`). On a personal account the key can also push to your repositories:
prefer a dedicated Git account (a "machine user") with read-only access to the repositories you deploy.
*Rotate key* creates a new one and replaces it on every host; then update it in your Git accounts.

**Use my own key.** To reuse a key your Git accounts already know (e.g. stored in Vaultwarden/Bitwarden),
*Settings › Deploy key › Use my own key* and paste its **private** key: OpenSSH format
(`-----BEGIN OPENSSH PRIVATE KEY-----`), ed25519, RSA or ECDSA, without a passphrase
(`ssh-keygen -p -N '' -f <key>` removes it from a copy). It replaces the generated key on every host,
stored encrypted, and is never shown again. Its fingerprint is shown in Settings to compare with your
Git provider. Every host then holds that key, with all its rights: prefer a key used only for deployments.
*Generate a new key* goes back to a key generated by NextPane.

> `Permission denied (publickey)` during `git fetch` means the key is not on a Git account that can read
> the repository. Compare the fingerprint in *Settings › Deploy key* with the keys listed by your Git
> provider. Keys in the host's **SSH keys** tab are only used to log into the host; git does not use them.

**App key (optional).** For an app that must only see its own repository: *App › Settings › App key ›
Generate a key for this app*, then add it to that repository as a read-only deploy key (GitHub
*Settings › Deploy keys*). It is generated on the host and its private half never leaves it. Git tries
it first, then the shared key.

The first connection accepts the provider's host key (`StrictHostKeyChecking=accept-new`) and pins it in
`/var/lib/nextpane/.ssh/known_hosts`. Pre-fill that file if you want to pin it yourself.

> HTTPS with a token in the URL (`https://user:token@host/repo.git`) also works, but the token is
> then stored in the app settings in clear text. Prefer the deploy key.

## SSH key library

*Settings › SSH key library* stores public keys once (laptop, CI…). A host's **SSH keys** tab then
lists the saved keys it does not have yet, each added with one click. Adding a key by hand on a host
also saves it to the library (checkbox). Forgetting a key from the library does not remove it from
hosts.

## Auto-deploy

Two complementary mechanisms, both provider-agnostic:

- **Polling** (always on for auto-deploy apps): the agent runs `git ls-remote` every
  `NEXTPANE_POLL_INTERVAL` seconds (60 by default) and the panel deploys when the head moved. Works
  behind NAT and with any Git server. A commit that failed is not retried automatically.
- **Webhook** (instant): *App › Deployments › Deploy hook* gives a secret URL. Add it as a push webhook:

  | Provider | Where | Content type |
  |---|---|---|
  | GitHub | *Settings › Webhooks › Add webhook* | `application/json` |
  | GitLab | *Settings › Webhooks*, trigger *Push events* | — |
  | Gitea / Forgejo | *Settings › Webhooks › Add webhook › Gitea/Forgejo* | `POST`, JSON |
  | Anything else | `curl -X POST https://panel/hooks/<id>/<secret>` | — |

  When the payload contains a `ref` (all the providers above), pushes to other branches are ignored.
  The secret is in the URL, so no provider-specific signature is needed.

Manual deploys: **Deploy** button, or `POST /api/apps/<id>/deploy` with `{"sha": "<commit>"}` for a
specific commit.

Auto-deploy reacts to the branch head **moving**: after a rollback or a redeploy of an older commit,
the app stays on that commit until the next push.

## Rollbacks

The 3 newest releases stay on the host. In *App › Deployments*, a successful deployment whose
release is still there has a **Rollback** button: `current` switches back to that folder and the app
restarts, without fetching or building (a second or two). The live release is marked `live`. Older
commits show **Redeploy** instead, which builds them again. The release command is not run on
rollback: roll the database back yourself if a migration has to be undone.
API: `POST /api/apps/<id>/rollback` with `{"sha": "<commit>"}`.

## Persistent paths

Each deploy is a fresh checkout, so files an app writes into its folder (uploads, a SQLite database,
`data/`…) would be left behind in the old release. List those paths in *Persistent paths*: they live in
`apps/<app>/shared/<path>` and every release gets a symlink to them. On the first deploy, what the
repository has at that path (file or directory) seeds the shared copy; otherwise an empty directory
is created. `node_modules` cannot be shared. Deleting the app deletes its persistent data too: back it up.

## Dependency security

*App › Security* lists the known vulnerabilities of the **live release** and its direct dependencies.

- **How:** the agent walks the release's `node_modules` (npm, pnpm, Yarn 1/berry with node_modules,
  bun), collects every installed `package@version`, direct and transitive, and sends that list to the
  npm registry's bulk advisory endpoint, the database behind `npm audit` (GitHub Advisory Database).
  It does not run the package manager, so the result is the same whatever the lockfile. Only package
  names and versions leave the host. Yarn Plug'n'Play (no `node_modules`) is not supported.
- **When:** after every successful deploy, once a day, and with *Scan now*. A scan that cannot reach
  the registry keeps the previous result. New critical or high vulnerabilities send the `security`
  notification.
- **Dependencies:** each `package.json` dependency with the range asked, the version installed and the
  latest on npm (*update* within the major version, *major update*, *deprecated*). The tab gives the
  command for the non-breaking updates.
- **Updating:** the panel never edits the host's `node_modules` (the next deploy would undo it, and the
  repository would not know). Update in the repository, commit the lockfile, push: auto-deploy does
  the rest. [Renovate](https://docs.renovatebot.com/) or Dependabot can open these pull requests for you.
- **Audit gate** (*Settings › Block deploys on*): after the install step, the deploy stops if a
  vulnerability at that severity or worse is found; the previous release keeps running and the log lists
  the advisories. If the registry cannot be reached, the deploy goes on with a warning: an outage of the
  registry must not block every deploy.

## Environment variables

*App › Environment*.

- Stored **encrypted** in the panel database (AES-256-GCM, key in `secret.key`).
- Pushed to the host over the agent's TLS WebSocket and written to `/etc/nextpane/apps/<app>.env`
  (root, 0600): systemd reads it, the `nextpane` user cannot.
- Available to the build (e.g. `NEXT_PUBLIC_*`) and at runtime. `PORT` and `NODE_ENV` are set by
  NextPane but your variables win.
- *Paste .env* imports a whole file. Values are masked until you click *Show*.
- Values cannot contain line breaks (systemd limitation): base64-encode multi-line secrets such as PEM keys.
- *Save* with *Apply now* restarts the app; otherwise changes apply at the next deploy.

### Export

Exporting secrets is where leaks happen, so it is guarded:

- you must type your **password** again,
- every export is written to the **audit log** (encrypted or plaintext),
- you are encouraged to set a **passphrase**: the file is then encrypted with AES-256-CBC + PBKDF2
  (600 000 iterations) in the standard OpenSSL format, and can be decrypted anywhere without NextPane:

```sh
openssl enc -d -aes-256-cbc -pbkdf2 -iter 600000 -md sha256 -a -A -in my-app.env.enc > my-app.env
```

## Cache

**Clear cache** deletes every *cache path* of the current release (default `.next/cache`, which holds
Next.js' image, fetch and ISR caches) as the `nextpane` user, then restarts the app. Add other paths
in the settings (`node_modules/.cache`, `.cache`, `public/generated`…). Paths are relative and cannot
contain `..`.

## Logs and actions

- **Logs**: `journalctl` of the app (100 to 3 000 lines, auto-refresh).
- **Start / Stop / Restart**: plain `systemctl` actions.
- **Deployments**: history with status, commit, trigger, duration and full build log.

## Deleting an app

*Settings › Delete app* stops and disables the unit, removes it, closes its firewall rules and deletes
its env file and folder on the host. If the host is offline you can still remove it from the panel;
files then stay on the host.

## Discord bots (discord.js)

A Discord bot is an app without a port. In **New app**, pick the type *Discord bot*: the port and
cache paths are cleared and the start command defaults to `node index.js`.

1. Put the bot token in the **Environment** tab as `DISCORD_TOKEN` (`DISCORD_BOT_TOKEN`, `BOT_TOKEN`
   and `TOKEN` are also read, in that order). It is encrypted at rest like every variable.
2. Deploy. After the deployment the agent finds `node_modules/discord.js` in the release, the app gets
   a *Discord bot* badge and a **Discord** tab.

The Discord tab shows:

- the bot identity, its status (process running, token accepted by Discord, no fatal error in the
  logs) and the discord.js version;
- **diagnostics**: Discord API answers plus known discord.js errors found in the last 300 log lines
  (invalid token, disallowed intents, missing module, missing permissions or access, late interaction
  replies, DNS problems), each with the fix;
- the privileged intents enabled in the Developer Portal;
- an **invite link** builder (no permissions, common permissions or administrator);
- the **servers** the bot is in, with a *Leave* action;
- the **global slash commands**, with a *Delete* action for stale ones. Guild-scoped commands are not
  listed.

The panel calls `discord.com` itself with the token, so the token never reaches the browser. Leaving a
server and deleting a command are recorded in the activity log. The panel needs outbound HTTPS to
`discord.com`, and the browser loads avatars from `cdn.discordapp.com`.
