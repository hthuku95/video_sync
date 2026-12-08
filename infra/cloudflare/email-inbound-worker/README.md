# Cloudflare inbound email Worker

This Worker receives mail for `support@videosync.ink`, forwards it to Gmail,
and posts a parsed reply to the VideoSync API.

## Deploy

```bash
cd infra/cloudflare/email-inbound-worker
npm install
npx wrangler secret put EMAIL_WEBHOOK_SECRET
npx wrangler deploy
```

Use the same `EMAIL_WEBHOOK_SECRET` that is set on the Render API service.

## Email Routing

In the Cloudflare dashboard for `videosync.ink`:

1. Email Routing → Email Workers.
2. Create/route `support@videosync.ink` to `videosync-email-inbound`.
3. Keep the Worker's Gmail forward as the human destination.

The Worker also posts to:

```text
https://vs-api-pro.onrender.com/api/webhooks/email/inbound
```

Current API token limitation: it can read Email Routing settings, but
`GET /zones/:zone/email/routing/rules` returns `403` because the token lacks
**Email Routing Rules:Edit**. Add that permission to the token or configure the
route in the dashboard.
