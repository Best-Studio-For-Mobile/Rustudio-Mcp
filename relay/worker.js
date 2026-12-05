// Rustudio MCP relay. Claude posts to /mcp/<token>; the phone long-polls
// /pull/<token> and answers on /reply/<token>/<id>.
import { DurableObject } from "cloudflare:workers";

export default {
  async fetch(request, env) {
    const [, kind, token] = new URL(request.url).pathname.split("/");
    if (!["mcp", "pull", "reply"].includes(kind) || !/^[0-9a-f]{32}$/.test(token || "")) {
      return new Response("not found", { status: 404 });
    }
    return env.RELAY.get(env.RELAY.idFromName(token)).fetch(request);
  },
};

export class Relay extends DurableObject {
  queue = [];          // jobs the phone has not taken yet
  pullers = [];        // phone polls waiting for a job
  pending = new Map(); // job id -> resolver for Claude's request
  seen = 0;            // last time the phone polled

  async fetch(request) {
    const [, kind, , id] = new URL(request.url).pathname.split("/");

    if (kind === "pull") {
      this.seen = Date.now();
      const job = this.queue.shift() || (await new Promise((resolve) => {
        const done = (j) => { clearTimeout(timer); resolve(j); };
        const timer = setTimeout(() => {
          this.pullers = this.pullers.filter((p) => p !== done);
          resolve(null);
        }, 20000);
        this.pullers.push(done);
      }));
      return job ? Response.json(job) : new Response(null, { status: 204 });
    }

    if (kind === "reply") {
      const answer = await request.json();
      this.pending.get(id)?.(answer);
      return new Response("ok");
    }

    if (request.method === "DELETE") return new Response("ok");
    if (request.method !== "POST") return new Response(null, { status: 405 });
    if (Date.now() - this.seen > 60000) {
      return new Response("Rustudio is not connected", { status: 503 });
    }

    const job = {
      id: crypto.randomUUID(),
      session: request.headers.get("mcp-session-id") || "",
      body: await request.text(),
    };
    const answered = new Promise((resolve) => {
      const timer = setTimeout(() => resolve(null), 150000);
      this.pending.set(job.id, (a) => { clearTimeout(timer); resolve(a); });
    });
    const puller = this.pullers.shift();
    if (puller) puller(job);
    else this.queue.push(job);

    const answer = await answered;
    this.pending.delete(job.id);
    this.queue = this.queue.filter((j) => j.id !== job.id);
    if (!answer) return new Response("Rustudio did not answer", { status: 504 });

    const headers = { "Content-Type": "application/json" };
    if (answer.session) headers["Mcp-Session-Id"] = answer.session;
    return new Response(answer.body || null, { status: answer.status, headers });
  }
}
// deploy
