# Your own Remote Control relay

`mikmik relay` is a server that you run yourself. A MikMik session connects to it with `/remote-control`, and you follow and answer the session from a phone or a browser. It needs no claude.ai account, so it also works with an API key, Amazon Bedrock, Google Vertex AI and Microsoft Foundry.

```
phone or browser ── HTTPS ──► mikmik relay ◄── HTTPS ── MikMik session
```

## Security

- A signed-in phone can run commands on your computers. It sends messages to a session and answers its permission requests. In `bypassPermissions` mode, a message runs tools without a question.
- The shared token gives the same access. Keep it secret, and give each relay its own token.
- The relay sees everything in a session. There is no end-to-end encryption between the phone and the computer. Run the relay on a server that you trust.
- One relay belongs to one person. Every signed-in device sees every session.
- Always use HTTPS outside your own computer. MikMik refuses an `http://` relay address, except for a loopback address such as `http://127.0.0.1:8350`.

## Start the relay

1. Create a shared token of at least 32 characters:

   ```sh
   openssl rand -hex 32
   ```

2. Start the relay with the token in the environment:

   ```sh
   MIKMIK_RELAY_TOKEN=<token> mikmik relay --public-url https://relay.example.com
   ```

The relay listens on `127.0.0.1:8350` and stops with `SIGINT` or `SIGTERM`.

| Option               | Environment variable      | Default                            | Meaning                                      |
|----------------------|---------------------------|------------------------------------|----------------------------------------------|
|                      | `MIKMIK_RELAY_TOKEN`      | required                           | Shared token, 32 visible ASCII characters up |
| `--host <host>`      | `MIKMIK_RELAY_HOST`       | `127.0.0.1`                        | Address to listen on                         |
| `--port <port>`      | `MIKMIK_RELAY_PORT`       | `8350`                             | Port to listen on                            |
| `--public-url <url>` | `MIKMIK_RELAY_PUBLIC_URL` | the address that the computer uses | Address that phones use                      |
| `--tls-cert <path>`  | `MIKMIK_RELAY_TLS_CERT`   | none                               | Certificate in PEM format                    |
| `--tls-key <path>`   | `MIKMIK_RELAY_TLS_KEY`    | none                               | Private key in PEM format                    |
| `--state-dir <path>` | `MIKMIK_RELAY_STATE_DIR`  | `~/.claude/mikmik-relay`           | Directory for the list of paired devices     |

The relay needs HTTPS in one of two ways: set `--tls-cert` and `--tls-key`, or put a reverse proxy in front of it.

### Reverse proxy

The proxy must pass event streams without a buffer, and it must allow a request body of 5 MB. Example for nginx:

```nginx
location / {
    proxy_pass http://127.0.0.1:8350;
    proxy_http_version 1.1;
    proxy_set_header Host $host;
    proxy_buffering off;
    proxy_read_timeout 1h;
    client_max_body_size 6m;
}
```

If the proxy changes the `Host` header, set `--public-url`. The relay refuses a change from a browser when the page address is neither the public address nor the `Host` header.

### What the relay stores

Messages, files and the session list stay in memory. The only file is `devices.json` in the state directory. It holds the name, the kind and the SHA-256 digest of the credential of each device.

After a restart, connected computers register their sessions again and send their recent history. Paired devices stay signed in. When you start the relay with another shared token, every device loses its access.

## Connect a computer

Set the address and the token in `~/.claude/settings.json`:

```json
{
  "mikmikRelayUrl": "https://relay.example.com",
  "mikmikRelayToken": "<token>"
}
```

The environment variables `MIKMIK_RELAY_URL` and `MIKMIK_RELAY_TOKEN` do the same and come before the file. An administrator can set both keys in the managed settings, which come before everything else. MikMik ignores the keys in the settings files of a project.

Then run `/remote-control` in a session. The first time, MikMik asks you to confirm the relay.

- When a relay is configured, `/remote-control` in a session always uses it and never the server of Anthropic. If the address or the token is not valid, the command stops with an error.
- `mikmik remote-control` and Remote Control through the SDK still use claude.ai.
- `disableRemoteControl` and the policy of an organization also turn the relay off.

## Sign in a phone

1. Run `/remote-control` again in the connected session and show the QR code.
2. Scan the code with the phone. The code works once and for five minutes.

Without a camera, open the address of the relay and enter the shared token. To take the access of a lost phone away, open **Devices** on another device and remove it.

The sign-in cookie needs HTTPS. Some browsers also refuse it on `http://127.0.0.1`.

## Limits

| What                                 | Limit                                              |
|--------------------------------------|----------------------------------------------------|
| Connected sessions                   | 64                                                 |
| Signed-in devices                    | 64                                                 |
| Files of one message                 | 16 files, 5 MB together                            |
| Files that wait for a computer       | 64 MB together                                     |
| Messages that wait for a computer    | 100 for each session                               |
| Events that a client can read again  | 2,000 events or 32 MB for each session             |
| One text or tool result on the phone | 64 KB, longer text is cut                          |
| Computer without a signal            | offline after 60 seconds, removed after 15 minutes |

## Client protocol, version 1

This part is for the authors of other clients, such as mobile apps. All paths start with `/client/v1`. Request and answer bodies are JSON, except for a file upload and the event stream. A client must ignore fields and events that it does not know.

### Errors

An error has a status of 400 or above and this body:

```json
{ "error": { "type": "session_not_found", "message": "This session is not connected to the relay." } }
```

A program reads `type`. A person reads `message`.

### Sign in

`POST /pair` takes a pairing code. `POST /login` takes the shared token.

```json
{ "code": "<code>", "kind": "ios", "name": "My phone" }
```

```json
{ "token": "<shared token>", "kind": "android", "name": "My phone" }
```

`kind` is `web`, `ios` or `android`. The QR code holds `https://<relay>/#pair=<code>&session=<session id>`.

For `ios` and `android`, the answer holds the credential of the device. It is shown only once:

```json
{ "device": { "id": "…", "name": "My phone", "kind": "ios", "created_at": "…", "current": true }, "token": "<credential>" }
```

Send it with every other request as `Authorization: Bearer <credential>`. A `web` client gets a `HttpOnly`, `Secure`, `SameSite=Strict` cookie instead, and each of its changes must carry the `Origin` header of the relay. Status 401 means that the device is no longer signed in.

### Requests

| Request                                        | Body                                 | Answer                                         |
|------------------------------------------------|--------------------------------------|------------------------------------------------|
| `GET /devices`                                 |                                      | `{"devices": [device]}`                        |
| `DELETE /devices/{id}`                         |                                      | `{}`                                           |
| `GET /sessions`                                |                                      | `{"sessions": [session]}`, newest first        |
| `GET /sessions/{id}/events?after={number}`     |                                      | Event stream                                   |
| `POST /sessions/{id}/files?name={name}`        | The bytes of the file                | `{"file": {"id", "name", "size", "is_image"}}` |
| `POST /sessions/{id}/messages`                 | `{"id", "text", "files"}`            | `{"id"}`                                       |
| `POST /sessions/{id}/permissions/{request_id}` | `{"decision", "answers", "message"}` | `{}`                                           |
| `POST /sessions/{id}/interrupt`                |                                      | `{}`                                           |

- **Session:** `id`, `title`, `host`, `cwd`, `created_at` (milliseconds), `approvals` (the number of open requests), and the fields of the `state` event.
- **Message:** `id` is a UUID that the client makes. If the client repeats a request with the same `id`, the relay sends the message once. `files` is a list of file ids from the same session. A message needs a text or a file.
- **Decision:** `allow`, `allow_session` or `deny`. `allow_session` is valid only when the request has `can_allow_session`. `message` is the reason for a `deny`. A request of the kind `question` needs `answers` with `allow`: an object with the text of each question as the key, and a text or a list of labels as the value.

### Events

The stream uses the format of server-sent events. Each event has a name, a JSON object as its data and, except for the first ones, a number as its `id`. A comment line arrives every 15 seconds when nothing happens.

To continue after a break, send the last number as `after` or in the `Last-Event-ID` header. A stream begins with `title`, `state` and the open `approval` events, which have no number. Then the missed events follow. When the relay no longer has them, it sends `reset` first and then everything that it has.

| Event             | Data                                                                                                                                   |
|-------------------|----------------------------------------------------------------------------------------------------------------------------------------|
| `message`         | `id`, `role`, `blocks`, `parent_tool_use_id` (the subagent call that it belongs to, or null), `historical` (true for earlier messages) |
| `state`           | `status` (`idle`, `running`, `waiting` or `offline`), `model`, `permission_mode`, `context` (`used_tokens`, `max_tokens`, or null)     |
| `approval`        | `request_id`, `kind`, `tool`, `title`, `description`, `path`, `input`, `input_truncated`, `can_allow_session`                          |
| `approval_closed` | `request_id`. Someone answered, or the session no longer needs an answer                                                               |
| `turn_end`        | `is_error`, and `text` when the turn failed                                                                                            |
| `title`           | `title`                                                                                                                                |
| `reset`           | Empty. Remove every message and open request                                                                                           |

`role` is `user`, `assistant` or `system`. The `kind` of an approval is `tool`, `question` or `plan`. The same `approval` can arrive again after a reconnect, so replace the one with the same `request_id`.

| Block         | Fields                                         |
|---------------|------------------------------------------------|
| `text`        | `text`, and `truncated` when it was cut        |
| `tool_use`    | `id`, `name`, `input`, `truncated`             |
| `tool_result` | `tool_use_id`, `text`, `is_error`, `truncated` |
| `file`        | `name`, `is_image`. A file that a phone sent   |

When `input_truncated` is true, the person does not see the whole input. Say so before you offer to allow it.
