---
title: Subscriptions
description: Create rest-hook and websocket Subscriptions, and see what they deliver and when.
---

ReFHIR delivers FHIR R4 `Subscription` resources with a `rest-hook` or a `websocket` channel, for
telling another system that a resource was created or updated.

:::note[Keeping a client current is a different job]
A Subscription reports one matching resource. It does not report that a resource stopped matching
or was deleted. To keep a screen or an agent's context current, use a
[live query](/docs/concepts/vs-subscriptions/) instead.
:::

## A rest-hook Subscription

The server sends only to public addresses unless you say otherwise. The example below sends to your
own machine, so first set this in `refhir.toml` and restart the server:

```toml
[features]
subscription_allowed_endpoints = ["http://127.0.0.1:9000"]
```

Each entry is a scheme, a host and a port, and must match the endpoint's exactly. In production, list
the receivers on your own network in the same way. A delivery to any other loopback, private or
internal address fails, and the Subscription's `error` says `the endpoint is not a public address`.

Post a `Subscription` whose channel names an endpoint:

```bash
curl -s -X POST http://127.0.0.1:8080/Subscription \
  -H 'Content-Type: application/fhir+json' \
  -d '{
    "resourceType": "Subscription",
    "status": "requested",
    "reason": "Tell me about active patients",
    "criteria": "Patient?active=true",
    "channel": {"type": "rest-hook", "endpoint": "http://127.0.0.1:9000/hook"}
  }'
```

These four fields are required, as in FHIR R4: `status`, `reason`, `criteria` and `channel.type`. A
rest-hook channel also needs `endpoint`. Leave one out and the answer is a `400` with
`Subscription.reason requires at least 1` (or the field you missed). The server assigns the id of
what it creates and returns it in `Location`.

`criteria` is a resource type, optionally followed by search parameters:
`Patient`, or `Patient?active=true`. With no parameters every resource of that type matches.

### What your endpoint receives

After a commit that creates or updates a matching resource, ReFHIR sends one `POST` with the whole
resource as the body and `Content-Type: application/fhir+json`. Any `2xx` answer counts as
delivered. A receiver can be this small:

```js
import http from "node:http";

http
  .createServer((req, res) => {
    let body = "";
    req.on("data", (chunk) => (body += chunk));
    req.on("end", () => {
      const resource = JSON.parse(body);
      console.log(`${req.method} ${req.url} ${resource.resourceType}/${resource.id}`);
      res.writeHead(204).end();
    });
  })
  .listen(9000, "127.0.0.1");
```

Create a matching patient, then update it, and the endpoint receives two `POST`s. Create a patient
with `active` set to `false` and it receives nothing, because that patient does not match.

## A websocket Subscription

Set the channel type to `websocket`. No endpoint is needed:

```bash
curl -s -X POST http://127.0.0.1:8080/Subscription \
  -H 'Content-Type: application/fhir+json' \
  -d '{
    "resourceType": "Subscription",
    "status": "requested",
    "reason": "Watch active patients",
    "criteria": "Patient?active=true",
    "channel": {"type": "websocket"}
  }'
```

Then connect to `GET /Subscription/<id>/$websocket` with the id from `Location`. It is an ordinary
WebSocket upgrade. The server sends nothing when you connect, and then one text frame per
notification, each holding the resource as JSON. There is no handshake frame and no heartbeat.

```js
import WebSocket from "ws";

const ws = new WebSocket(`ws://127.0.0.1:8080/Subscription/${id}/$websocket`);
ws.on("message", (data) => {
  const resource = JSON.parse(data.toString());
  console.log(`${resource.resourceType}/${resource.id} active=${resource.active}`);
});
```

With SMART on, the route needs a bearer token like any other request. A notification sent while no
socket is connected is not kept.

## What to expect from delivery

- **Only creates and updates are notified.** A delete sends nothing. A resource that stops
  matching sends nothing, and neither does a resource that never matched.
- **A notification carries the version that matched.** Each write is judged as it was when it was
  committed. If the resource has changed since, you still get the version that matched, and one
  notification for each later version that matches. Read the resource for its current state.
- **`status` shows whether a rest-hook works.** When a notification fails for good, the server sets
  `status` to `error` and says why in `error`. It keeps sending new ones, and the next that gets
  through sets `status` back to `active`. The server does not move `requested` to `active`.
- **`criteria` are read as a `GET` of the same URL.** Write a `+` in a value as `%2B`. If the server
  cannot search by them (an unknown parameter, a date it cannot read), the write is refused with
  `400`. When an upgrade or a package makes it unable to, `status` becomes `error` and `error` says
  why, for a websocket Subscription too. See
  [Subscriptions](/docs/guides/fhir-api/#subscriptions).
- **`off` stops delivery.** Set `status` to `off` to pause a Subscription. What was waiting to be
  sent is dropped, and the server never changes a Subscription that is `off`.
- **`channel.header` is sent with each rest-hook notification.** Each entry is `Name: value`, for
  example `Authorization: Bearer <token>`. Anyone who can read the Subscription can read its headers,
  so use a credential that is good only for that receiver. See
  [Subscriptions](/docs/guides/fhir-api/#subscriptions) for the headers you cannot set.
- **`channel.payload` and `end` are ignored.** The body is always the whole resource, and a
  Subscription does not expire.
- **A slow receiver holds up only its own notifications.** Those of other Subscriptions still go
  out.
- **Retries are short and in memory.** A failed delivery is tried three times in quick succession,
  then again every couple of seconds, up to eight attempts in about ten seconds. After that the
  notification is dropped and `status` becomes `error`. Notifications wait in memory, so those not
  yet sent, or waiting for a retry, do not survive a restart.
- **No ordering or exactly-once guarantee.** A retry can arrive after a newer notification.
- **The primary delivers.** Subscription delivery and the `$websocket` route live on the primary,
  not on a standby or a replica.
- **R4 only.** The `Subscription` resource is implemented. R5 topic-based subscriptions are not.

To keep a screen or a process in step with the current result, use a live query instead. See
[Real-time FHIR: live queries and Subscriptions](/docs/concepts/vs-subscriptions/).
