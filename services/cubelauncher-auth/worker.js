// CubeLauncher Account, Yggdrasil (authlib-injector), and Skin Backend
// Runs 100% on Cloudflare Workers Free Tier + D1 (zero VPS).

const TOKEN_TTL_SECONDS = 60 * 60 * 24 * 30; // 30 days
const JOIN_TTL_SECONDS = 60;
const MAX_SKIN_BYTES = 64 * 1024; // 64 KB
const PBKDF2_ITERATIONS = 100_000;
const PNG_MAGIC = [0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a];

const USERNAME_RE = /^[a-zA-Z0-9_]{3,16}$/;
const HEX64_RE = /^[0-9a-f]{64}$/;

let cachedPrivateKey = null;

function corsHeaders() {
  return {
    "Access-Control-Allow-Origin": "*",
    "Access-Control-Allow-Methods": "GET, POST, PUT, DELETE, OPTIONS",
    "Access-Control-Allow-Headers": "Content-Type, Authorization",
  };
}

function jsonResponse(body, status = 200, extraHeaders = {}) {
  return new Response(JSON.stringify(body), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      ...corsHeaders(),
      ...extraHeaders,
    },
  });
}

function yggError(error, errorMessage, status = 403) {
  return jsonResponse({ error, errorMessage }, status);
}

function bytesToHex(bytes) {
  let out = "";
  for (let i = 0; i < bytes.length; i++) {
    out += bytes[i].toString(16).padStart(2, "0");
  }
  return out;
}

function bytesToBase64(bytes) {
  let bin = "";
  const chunkSize = 0x8000;
  for (let i = 0; i < bytes.length; i += chunkSize) {
    bin += String.fromCharCode(...bytes.subarray(i, i + chunkSize));
  }
  return btoa(bin);
}

function base64ToBytes(b64) {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) {
    bytes[i] = bin.charCodeAt(i);
  }
  return bytes;
}

function utf8ToBase64(str) {
  return bytesToBase64(new TextEncoder().encode(str));
}

function randomHex(numBytes) {
  const buf = new Uint8Array(numBytes);
  crypto.getRandomValues(buf);
  return bytesToHex(buf);
}

function stripUuid(u) {
  return String(u || "").replace(/-/g, "").toLowerCase();
}

function formatUuidDashed(hex32) {
  const s = stripUuid(hex32);
  if (s.length !== 32) return s;
  return `${s.slice(0, 8)}-${s.slice(8, 12)}-${s.slice(12, 16)}-${s.slice(16, 20)}-${s.slice(20)}`;
}

function constantTimeEqual(a, b) {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a[i] ^ b[i];
  }
  return diff === 0;
}

async function sha256Hex(bytes) {
  const digest = await crypto.subtle.digest("SHA-256", bytes);
  return bytesToHex(new Uint8Array(digest));
}

async function hashPassword(password) {
  const salt = new Uint8Array(16);
  crypto.getRandomValues(salt);
  const key = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(password),
    "PBKDF2",
    false,
    ["deriveBits"]
  );
  const bits = await crypto.subtle.deriveBits(
    { name: "PBKDF2", salt, iterations: PBKDF2_ITERATIONS, hash: "SHA-256" },
    key,
    256
  );
  return `pbkdf2$${PBKDF2_ITERATIONS}$${bytesToBase64(salt)}$${bytesToBase64(new Uint8Array(bits))}`;
}

async function verifyPassword(password, stored) {
  const parts = String(stored || "").split("$");
  if (parts.length !== 4 || parts[0] !== "pbkdf2") return false;
  const iterations = parseInt(parts[1], 10);
  if (!Number.isFinite(iterations) || iterations < 10_000 || iterations > 300_000) return false;
  const salt = base64ToBytes(parts[2]);
  const expected = base64ToBytes(parts[3]);
  const key = await crypto.subtle.importKey(
    "raw",
    new TextEncoder().encode(password),
    "PBKDF2",
    false,
    ["deriveBits"]
  );
  const bits = await crypto.subtle.deriveBits(
    { name: "PBKDF2", salt, iterations, hash: "SHA-256" },
    key,
    expected.length * 8
  );
  return constantTimeEqual(new Uint8Array(bits), expected);
}

function pemToArrayBuffer(pem) {
  const b64 = pem
    .replace(/-----BEGIN [A-Z ]+-----/g, "")
    .replace(/-----END [A-Z ]+-----/g, "")
    .replace(/\s+/g, "");
  return base64ToBytes(b64).buffer;
}

async function getSigningKey(env) {
  if (cachedPrivateKey) return cachedPrivateKey;
  if (!env.SIGNING_PRIVATE_KEY_PEM) return null;
  const pkcs8 = pemToArrayBuffer(env.SIGNING_PRIVATE_KEY_PEM);
  cachedPrivateKey = await crypto.subtle.importKey(
    "pkcs8",
    pkcs8,
    { name: "RSASSA-PKCS1-v1_5", hash: "SHA-1" },
    false,
    ["sign"]
  );
  return cachedPrivateKey;
}

async function signTextureValue(valueBase64, env) {
  const key = await getSigningKey(env);
  if (!key) return null;
  const sig = await crypto.subtle.sign(
    "RSASSA-PKCS1-v1_5",
    key,
    new TextEncoder().encode(valueBase64)
  );
  return bytesToBase64(new Uint8Array(sig));
}

function buildTexturePayload(user, origin) {
  const textures = {};
  if (user.skin_hash) {
    textures.SKIN = {
      url: `${origin}/textures/${user.skin_hash}.png`,
      ...(user.skin_model === "slim" ? { metadata: { model: "slim" } } : {}),
    };
  }
  if (user.cape_hash) {
    textures.CAPE = {
      url: `${origin}/textures/${user.cape_hash}.png`,
    };
  }
  return {
    timestamp: Date.now(),
    profileId: user.uuid,
    profileName: user.username,
    textures,
  };
}

async function buildSignedProfile(user, origin, env, includeSignature = true) {
  const texturesPayload = buildTexturePayload(user, origin);
  const value = utf8ToBase64(JSON.stringify(texturesPayload));
  const prop = { name: "textures", value };
  if (includeSignature) {
    const signature = await signTextureValue(value, env);
    if (signature) prop.signature = signature;
  }
  return {
    id: user.uuid,
    name: user.username,
    properties: [prop],
  };
}

function isValidPng(bytes) {
  if (bytes.length < 24 || bytes.length > MAX_SKIN_BYTES) return false;
  for (let i = 0; i < PNG_MAGIC.length; i++) {
    if (bytes[i] !== PNG_MAGIC[i]) return false;
  }
  return true;
}

function nowSec() {
  return Math.floor(Date.now() / 1000);
}

async function getBearerUser(request, env) {
  const authHeader = request.headers.get("Authorization") || "";
  const match = authHeader.match(/^Bearer\s+(.+)$/i);
  if (!match) return null;
  const token = match[1].trim();
  if (!token) return null;
  const row = await env.DB.prepare(
    `SELECT u.uuid, u.username, u.skin_hash, u.skin_model, u.cape_hash, t.access_token, t.client_token, t.expires_at
     FROM tokens t JOIN users u ON u.uuid = t.user_uuid
     WHERE t.access_token = ?`
  )
    .bind(token)
    .first();
  if (!row || row.expires_at < nowSec()) return null;
  return row;
}

async function issueToken(env, userUuid, clientToken) {
  const accessToken = randomHex(32);
  const ct = clientToken && String(clientToken).trim() ? String(clientToken).trim() : randomHex(16);
  const now = nowSec();
  await env.DB.prepare(
    `INSERT INTO tokens (access_token, client_token, user_uuid, created_at, expires_at)
     VALUES (?, ?, ?, ?, ?)`
  )
    .bind(accessToken, ct, userUuid, now, now + TOKEN_TTL_SECONDS)
    .run();
  return { accessToken, clientToken: ct };
}

async function parseJson(request) {
  try {
    return await request.json();
  } catch {
    return null;
  }
}

export default {
  async fetch(request, env) {
    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers: corsHeaders() });
    }

    const url = new URL(request.url);
    const origin = url.origin;
    const path = url.pathname.replace(/\/+$/, "") || "/";

    try {
      // ------------------------------------------------------------------
      // 1. Yggdrasil / authlib-injector discovery metadata
      // ------------------------------------------------------------------
      if (request.method === "GET" && path === "/") {
        return jsonResponse({
          meta: {
            serverName: "CubeLauncher",
            implementationName: "cubelauncher-auth",
            implementationVersion: "1.0.0",
            links: {
              homepage: "https://cubelaunchermc.vercel.app",
              register: "https://cubelaunchermc.vercel.app",
            },
          },
          skinDomains: [url.hostname, "localhost"],
          signaturePublickey: env.SIGNING_PUBLIC_KEY_PEM || "",
        });
      }

      // ------------------------------------------------------------------
      // 2. Register new CubeLauncher account
      // ------------------------------------------------------------------
      if (request.method === "POST" && path === "/api/register") {
        const body = await parseJson(request);
        const username = String(body?.username || "").trim();
        const password = String(body?.password || "");
        if (!USERNAME_RE.test(username)) {
          return yggError(
            "IllegalArgumentException",
            "Username must be 3-16 characters and contain only letters, numbers, or underscores.",
            400
          );
        }
        if (password.length < 6 || password.length > 128) {
          return yggError(
            "IllegalArgumentException",
            "Password must be between 6 and 128 characters.",
            400
          );
        }
        const usernameLower = username.toLowerCase();
        const existing = await env.DB.prepare("SELECT uuid FROM users WHERE username_lower = ?")
          .bind(usernameLower)
          .first();
        if (existing) {
          return yggError("ForbiddenOperationException", "That username is already registered.", 409);
        }

        const uuid = stripUuid(crypto.randomUUID());
        const passwordHash = await hashPassword(password);
        await env.DB.prepare(
          `INSERT INTO users (uuid, username, username_lower, password_hash, skin_model, created_at)
           VALUES (?, ?, ?, ?, 'classic', ?)`
        )
          .bind(uuid, username, usernameLower, passwordHash, nowSec())
          .run();

        const { accessToken, clientToken } = await issueToken(env, uuid, body?.clientToken);
        const profile = { id: uuid, name: username };
        return jsonResponse(
          {
            accessToken,
            clientToken,
            availableProfiles: [profile],
            selectedProfile: profile,
            user: { id: uuid, username, properties: [] },
          },
          201
        );
      }

      // ------------------------------------------------------------------
      // 3. Login (both /api/login and Yggdrasil /authserver/authenticate)
      // ------------------------------------------------------------------
      if (
        request.method === "POST" &&
        (path === "/api/login" || path === "/authserver/authenticate")
      ) {
        const body = await parseJson(request);
        const username = String(body?.username || "").trim();
        const password = String(body?.password || "");
        if (!username || !password) {
          return yggError("ForbiddenOperationException", "Username and password are required.", 403);
        }

        const user = await env.DB.prepare(
          `SELECT uuid, username, password_hash, skin_hash, skin_model, cape_hash
           FROM users WHERE username_lower = ?`
        )
          .bind(username.toLowerCase())
          .first();

        if (!user || !(await verifyPassword(password, user.password_hash))) {
          return yggError(
            "ForbiddenOperationException",
            "Invalid credentials. Invalid username or password.",
            403
          );
        }

        const { accessToken, clientToken } = await issueToken(env, user.uuid, body?.clientToken);
        const profile = {
          id: user.uuid,
          name: user.username,
        };
        const resp = {
          accessToken,
          clientToken,
          availableProfiles: [profile],
          selectedProfile: profile,
        };
        if (body?.requestUser || path === "/api/login") {
          resp.user = {
            id: user.uuid,
            username: user.username,
            properties: [],
          };
        }
        return jsonResponse(resp, 200);
      }

      // ------------------------------------------------------------------
      // 4. Yggdrasil token refresh / validate / invalidate / signout
      // ------------------------------------------------------------------
      if (request.method === "POST" && path === "/authserver/refresh") {
        const body = await parseJson(request);
        const oldToken = String(body?.accessToken || "").trim();
        if (!oldToken) {
          return yggError("ForbiddenOperationException", "Invalid token.", 403);
        }
        const row = await env.DB.prepare(
          `SELECT t.access_token, t.client_token, t.expires_at, u.uuid, u.username
           FROM tokens t JOIN users u ON u.uuid = t.user_uuid
           WHERE t.access_token = ?`
        )
          .bind(oldToken)
          .first();
        if (!row || row.expires_at < nowSec()) {
          return yggError("ForbiddenOperationException", "Invalid token.", 403);
        }
        if (body?.clientToken && body.clientToken !== row.client_token) {
          return yggError("ForbiddenOperationException", "Invalid client token.", 403);
        }

        await env.DB.prepare("DELETE FROM tokens WHERE access_token = ?").bind(oldToken).run();
        const { accessToken, clientToken } = await issueToken(env, row.uuid, row.client_token);
        const profile = { id: row.uuid, name: row.username };
        const resp = { accessToken, clientToken, selectedProfile: profile };
        if (body?.requestUser) {
          resp.user = { id: row.uuid, username: row.username, properties: [] };
        }
        return jsonResponse(resp, 200);
      }

      if (request.method === "POST" && path === "/authserver/validate") {
        const body = await parseJson(request);
        const token = String(body?.accessToken || "").trim();
        const row = await env.DB.prepare(
          "SELECT client_token, expires_at FROM tokens WHERE access_token = ?"
        )
          .bind(token)
          .first();
        if (
          !row ||
          row.expires_at < nowSec() ||
          (body?.clientToken && body.clientToken !== row.client_token)
        ) {
          return yggError("ForbiddenOperationException", "Invalid token.", 403);
        }
        return new Response(null, { status: 204, headers: corsHeaders() });
      }

      if (request.method === "POST" && path === "/authserver/invalidate") {
        const body = await parseJson(request);
        const token = String(body?.accessToken || "").trim();
        if (token) {
          await env.DB.prepare("DELETE FROM tokens WHERE access_token = ?").bind(token).run();
        }
        return new Response(null, { status: 204, headers: corsHeaders() });
      }

      if (request.method === "POST" && path === "/authserver/signout") {
        const body = await parseJson(request);
        const username = String(body?.username || "").trim();
        const password = String(body?.password || "");
        const user = await env.DB.prepare(
          "SELECT uuid, password_hash FROM users WHERE username_lower = ?"
        )
          .bind(username.toLowerCase())
          .first();
        if (!user || !(await verifyPassword(password, user.password_hash))) {
          return yggError(
            "ForbiddenOperationException",
            "Invalid credentials. Invalid username or password.",
            403
          );
        }
        await env.DB.prepare("DELETE FROM tokens WHERE user_uuid = ?").bind(user.uuid).run();
        return new Response(null, { status: 204, headers: corsHeaders() });
      }

      // ------------------------------------------------------------------
      // 5. Account profile & skin upload/delete API
      // ------------------------------------------------------------------
      if (request.method === "GET" && path === "/api/me") {
        const user = await getBearerUser(request, env);
        if (!user) return yggError("ForbiddenOperationException", "Unauthorized.", 401);
        return jsonResponse({
          uuid: formatUuidDashed(user.uuid),
          id: user.uuid,
          username: user.username,
          skinUrl: user.skin_hash ? `${origin}/textures/${user.skin_hash}.png` : null,
          skinModel: user.skin_model || "classic",
        });
      }

      if (
        (request.method === "POST" && path === "/api/skin") ||
        (request.method === "PUT" && /^\/api\/user\/profile\/[0-9a-f-]+\/skin$/i.test(path))
      ) {
        const user = await getBearerUser(request, env);
        if (!user) return yggError("ForbiddenOperationException", "Unauthorized.", 401);

        let pngBytes;
        let model = "classic";
        const ct = request.headers.get("Content-Type") || "";
        if (ct.includes("multipart/form-data")) {
          const form = await request.formData();
          const file = form.get("file");
          if (!file || typeof file.arrayBuffer !== "function") {
            return yggError("IllegalArgumentException", "Missing skin PNG file.", 400);
          }
          pngBytes = new Uint8Array(await file.arrayBuffer());
          const m = String(form.get("model") || form.get("variant") || "classic").toLowerCase();
          model = m === "slim" ? "slim" : "classic";
        } else {
          const body = await parseJson(request);
          if (!body?.pngBase64) {
            return yggError("IllegalArgumentException", "Missing pngBase64 field.", 400);
          }
          try {
            pngBytes = base64ToBytes(String(body.pngBase64));
          } catch {
            return yggError("IllegalArgumentException", "Invalid base64 skin data.", 400);
          }
          const m = String(body?.model || body?.variant || "classic").toLowerCase();
          model = m === "slim" ? "slim" : "classic";
        }

        if (!isValidPng(pngBytes)) {
          return yggError(
            "IllegalArgumentException",
            "Skin must be a valid PNG file under 64 KB.",
            400
          );
        }

        const hash = await sha256Hex(pngBytes);
        await env.DB.prepare(
          `INSERT OR IGNORE INTO textures (hash, png_b64, size, created_at)
           VALUES (?, ?, ?, ?)`
        )
          .bind(hash, bytesToBase64(pngBytes), pngBytes.length, nowSec())
          .run();

        await env.DB.prepare("UPDATE users SET skin_hash = ?, skin_model = ? WHERE uuid = ?")
          .bind(hash, model, user.uuid)
          .run();

        const updatedUser = { ...user, skin_hash: hash, skin_model: model };
        const profile = await buildSignedProfile(updatedUser, origin, env, true);
        return jsonResponse({
          uuid: formatUuidDashed(user.uuid),
          skinHash: hash,
          skinUrl: `${origin}/textures/${hash}.png`,
          skinModel: model,
          profile,
        });
      }

      if (request.method === "DELETE" && path === "/api/skin") {
        const user = await getBearerUser(request, env);
        if (!user) return yggError("ForbiddenOperationException", "Unauthorized.", 401);
        await env.DB.prepare("UPDATE users SET skin_hash = NULL, skin_model = 'classic' WHERE uuid = ?")
          .bind(user.uuid)
          .run();
        return new Response(null, { status: 204, headers: corsHeaders() });
      }

      // ------------------------------------------------------------------
      // 6. Yggdrasil sessionserver (join / hasJoined / profile)
      // ------------------------------------------------------------------
      if (request.method === "POST" && path === "/sessionserver/session/minecraft/join") {
        const body = await parseJson(request);
        const accessToken = String(body?.accessToken || "").trim();
        const selectedProfile = stripUuid(body?.selectedProfile);
        const serverId = String(body?.serverId || "").trim();
        if (!accessToken || !selectedProfile || !serverId) {
          return yggError("ForbiddenOperationException", "Missing join fields.", 403);
        }
        const row = await env.DB.prepare(
          "SELECT user_uuid, expires_at FROM tokens WHERE access_token = ?"
        )
          .bind(accessToken)
          .first();
        if (!row || row.expires_at < nowSec() || row.user_uuid !== selectedProfile) {
          return yggError("ForbiddenOperationException", "Invalid token.", 403);
        }
        await env.DB.prepare(
          `INSERT OR REPLACE INTO join_sessions (server_id, user_uuid, selected_profile, expires_at)
           VALUES (?, ?, ?, ?)`
        )
          .bind(serverId, row.user_uuid, selectedProfile, nowSec() + JOIN_TTL_SECONDS)
          .run();
        return new Response(null, { status: 204, headers: corsHeaders() });
      }

      if (request.method === "GET" && path === "/sessionserver/session/minecraft/hasJoined") {
        const username = String(url.searchParams.get("username") || "").trim();
        const serverId = String(url.searchParams.get("serverId") || "").trim();
        if (!username || !serverId) {
          return new Response(null, { status: 204, headers: corsHeaders() });
        }
        const row = await env.DB.prepare(
          `SELECT u.uuid, u.username, u.skin_hash, u.skin_model, u.cape_hash, j.expires_at
           FROM join_sessions j JOIN users u ON u.uuid = j.user_uuid
           WHERE j.server_id = ? AND u.username_lower = ?`
        )
          .bind(serverId, username.toLowerCase())
          .first();
        await env.DB.prepare("DELETE FROM join_sessions WHERE server_id = ?").bind(serverId).run();
        if (!row || row.expires_at < nowSec()) {
          return new Response(null, { status: 204, headers: corsHeaders() });
        }
        return jsonResponse(await buildSignedProfile(row, origin, env, true));
      }

      const profileMatch = path.match(/^\/sessionserver\/session\/minecraft\/profile\/([0-9a-f-]+)$/i);
      if (request.method === "GET" && profileMatch) {
        const uuid = stripUuid(profileMatch[1]);
        const unsigned = url.searchParams.get("unsigned") !== "false";
        const user = await env.DB.prepare(
          "SELECT uuid, username, skin_hash, skin_model, cape_hash FROM users WHERE uuid = ?"
        )
          .bind(uuid)
          .first();
        if (!user) return new Response(null, { status: 204, headers: corsHeaders() });
        return jsonResponse(await buildSignedProfile(user, origin, env, !unsigned));
      }

      // ------------------------------------------------------------------
      // 7. Username <-> UUID lookup APIs (used by authlib-injector & servers)
      // ------------------------------------------------------------------
      const nameMatch = path.match(/^\/api\/users\/profiles\/minecraft\/([^/]+)$/i);
      if (request.method === "GET" && nameMatch) {
        const name = decodeURIComponent(nameMatch[1]).toLowerCase();
        const user = await env.DB.prepare("SELECT uuid, username FROM users WHERE username_lower = ?")
          .bind(name)
          .first();
        if (!user) return new Response(null, { status: 204, headers: corsHeaders() });
        return jsonResponse({ id: user.uuid, name: user.username });
      }

      if (request.method === "POST" && path === "/api/profiles/minecraft") {
        const names = await parseJson(request);
        if (!Array.isArray(names)) return jsonResponse([]);
        const clean = [...new Set(names.slice(0, 10).map((n) => String(n).trim().toLowerCase()).filter(Boolean))];
        if (clean.length === 0) return jsonResponse([]);
        const placeholders = clean.map(() => "?").join(",");
        const rows = await env.DB.prepare(
          `SELECT uuid, username FROM users WHERE username_lower IN (${placeholders})`
        )
          .bind(...clean)
          .all();
        return jsonResponse((rows.results || []).map((u) => ({ id: u.uuid, name: u.username })));
      }

      // ------------------------------------------------------------------
      // 8. Public skin texture serving (edge-cached forever by SHA-256 hash)
      // ------------------------------------------------------------------
      const texMatch = path.match(/^\/textures\/([0-9a-f]{64})\.png$/i);
      if (request.method === "GET" && texMatch) {
        const hash = texMatch[1].toLowerCase();
        if (!HEX64_RE.test(hash)) return new Response("Not found", { status: 404 });
        const row = await env.DB.prepare("SELECT png_b64 FROM textures WHERE hash = ?")
          .bind(hash)
          .first();
        if (!row) return new Response("Not found", { status: 404 });
        const bytes = base64ToBytes(row.png_b64);
        return new Response(bytes, {
          status: 200,
          headers: {
            "Content-Type": "image/png",
            "Cache-Control": "public, max-age=31536000, immutable",
            ...corsHeaders(),
          },
        });
      }

      return jsonResponse({ error: "NotFound", errorMessage: `Unknown route: ${path}` }, 404);
    } catch (err) {
      console.error("Worker error:", err);
      return jsonResponse(
        { error: "InternalServerError", errorMessage: "Internal server error." },
        500
      );
    }
  },
};
