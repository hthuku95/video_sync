import PostalMime from "postal-mime";

function htmlToText(html) {
  return (html || "")
    .replace(/<style[\s\S]*?<\/style>/gi, " ")
    .replace(/<script[\s\S]*?<\/script>/gi, " ")
    .replace(/<[^>]+>/g, " ")
    .replace(/&nbsp;/gi, " ")
    .replace(/&amp;/gi, "&")
    .replace(/&lt;/gi, "<")
    .replace(/&gt;/gi, ">")
    .replace(/\s+/g, " ")
    .trim();
}

export default {
  async email(message, env) {
    // Preserve the human inbox first. A malformed MIME body must never stop
    // support@videosync.ink from reaching Gmail.
    try {
      await message.forward(env.FORWARD_TO);
    } catch (error) {
      console.error("forward to Gmail failed", error);
    }

    let parsed;
    try {
      parsed = await PostalMime.parse(message.raw);
    } catch (error) {
      console.error("MIME parse failed; Gmail forward already completed", error);
      return;
    }

    const payload = {
      from: parsed.from?.address || message.from,
      to: message.to,
      subject: parsed.subject || message.headers.get("subject") || "",
      text: parsed.text || htmlToText(parsed.html),
      message_id: parsed.messageId || message.headers.get("message-id") || "",
      in_reply_to: parsed.inReplyTo || message.headers.get("in-reply-to") || "",
    };

    const response = await fetch(env.APP_WEBHOOK_URL, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-webhook-secret": env.EMAIL_WEBHOOK_SECRET,
      },
      body: JSON.stringify(payload),
    });

    if (!response.ok) {
      // Do not throw: Cloudflare would retry and duplicate the Gmail forward.
      // The app logs/ignores unknown senders and dedupes by provider message id.
      console.error("inbound webhook failed", response.status, await response.text());
    }
  },
};
