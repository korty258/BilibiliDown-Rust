import http from "node:http";
import https from "node:https";
import net from "node:net";
import { URL } from "node:url";
import { generateSelfSignedCert } from "./self-signed-cert.mjs";
import {
  buildDanmakuDeflateXml,
  buildValidAacAudioM4s,
  buildValidH264VideoM4s,
  VALID_TINY_JPEG,
} from "./media-fixtures.mjs";

const args = process.argv.slice(2);
function argVal(name, fallback) {
  const idx = args.indexOf(name);
  return idx >= 0 && args[idx + 1] ? args[idx + 1] : fallback;
}

const PORT = Number(argVal("--port", "18899"));
const HOST = argVal("--host", "127.0.0.1");

const FAST_VIDEO_M4S = buildValidH264VideoM4s(25);
const FAST_AUDIO_M4S = buildValidAacAudioM4s(44);
// Larger stream for deterministic pause / resume / cancel / crash-recovery tests
const SLOW_VIDEO_M4S = buildValidH264VideoM4s(600);
const SLOW_AUDIO_M4S = buildValidAacAudioM4s(200);
const DANMAKU_BYTES = buildDanmakuDeflateXml();

const state = {
  qrPollCount: 0,
  qrMode: "waiting", // waiting | scanned | success | expired
  slowChunkBytes: 4096,
  slowDelayMs: 60,
  requests: [],
  webhooks: [],
};

const VIDEOS = {
  BV1E2E000001: {
    aid: 10000001,
    bvid: "BV1E2E000001",
    title: "BilibiliDown E2E 离线测试视频",
    desc: "用于自动化回归验证的多P测试视频",
    pic: "https://i0.hdslb.com/bfs/archive/mock_cover.jpg",
    pubdate: 1735000000,
    owner: { mid: 5201314, name: "E2E测试UP主", face: "https://i0.hdslb.com/bfs/archive/mock_cover.jpg" },
    pages: [
      { cid: 100001, page: 1, part: "第1P 架构演示", duration: 1 },
      { cid: 100002, page: 2, part: "第2P 混流校验", duration: 1 },
    ],
  },
  BV1E2E000002: {
    aid: 10000002,
    bvid: "BV1E2E000002",
    title: "E2E 慢速流断点测试",
    desc: "用于测试暂停、续传、取消与崩溃恢复",
    pic: "https://i0.hdslb.com/bfs/archive/mock_cover.jpg",
    pubdate: 1735000100,
    owner: { mid: 5201314, name: "E2E测试UP主", face: "https://i0.hdslb.com/bfs/archive/mock_cover.jpg" },
    pages: [{ cid: 200001, page: 1, part: "慢速分片流", duration: 24 }],
  },
  BV1E2E000003: {
    aid: 10000003,
    bvid: "BV1E2E000003",
    title: "Rust 自动化教程第1课",
    desc: "用于验证批量规则标题正则过滤",
    pic: "https://i0.hdslb.com/bfs/archive/mock_cover.jpg",
    pubdate: 1735000200,
    owner: { mid: 5201314, name: "E2E测试UP主", face: "https://i0.hdslb.com/bfs/archive/mock_cover.jpg" },
    pages: [{ cid: 300001, page: 1, part: "教程正片", duration: 1 }],
  },
};

function readBody(req) {
  return new Promise((resolve) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => resolve(Buffer.concat(chunks).toString("utf8")));
  });
}

function sendJson(res, obj, status = 200, extraHeaders = {}) {
  const body = Buffer.from(JSON.stringify(obj), "utf8");
  res.writeHead(status, {
    "Content-Type": "application/json; charset=utf-8",
    "Content-Length": String(body.length),
    ...extraHeaders,
  });
  res.end(body);
}

function hasValidCookie(req) {
  const cookie = String(req.headers.cookie || "");
  return cookie.includes("SESSDATA=valid_e2e_sess");
}

function resolveVideoByBvidOrAid(urlObj) {
  const bvid = urlObj.searchParams.get("bvid");
  if (bvid && VIDEOS[bvid]) return VIDEOS[bvid];
  const aid = Number(urlObj.searchParams.get("aid") || urlObj.searchParams.get("avid") || "0");
  if (aid) {
    return Object.values(VIDEOS).find((v) => v.aid === aid) || null;
  }
  return VIDEOS.BV1E2E000001;
}

function serveMediaWithRange(req, res, buf, etag, contentType, throttle) {
  const total = buf.length;
  const rangeHeader = req.headers.range;
  let start = 0;
  let end = total - 1;
  let status = 200;

  if (rangeHeader) {
    const m = /^bytes=(\d*)-(\d*)$/i.exec(String(rangeHeader).trim());
    if (!m) {
      res.writeHead(416, { "Content-Range": `bytes */${total}` });
      res.end();
      return;
    }
    start = m[1] === "" ? 0 : Number(m[1]);
    end = m[2] === "" ? total - 1 : Math.min(Number(m[2]), total - 1);
    if (start >= total || start > end) {
      res.writeHead(416, { "Content-Range": `bytes */${total}` });
      res.end();
      return;
    }
    status = 206;
  }

  const slice = buf.subarray(start, end + 1);
  const headers = {
    "Content-Type": contentType,
    "Accept-Ranges": "bytes",
    ETag: etag,
    "Content-Length": String(slice.length),
  };
  if (status === 206) {
    headers["Content-Range"] = `bytes ${start}-${end}/${total}`;
  }

  res.writeHead(status, headers);
  if (req.method === "HEAD") {
    res.end();
    return;
  }

  if (!throttle || state.slowDelayMs <= 0) {
    res.end(slice);
    return;
  }

  let offset = 0;
  const chunkSize = Math.max(1024, state.slowChunkBytes);
  let closed = false;
  res.on("close", () => {
    closed = true;
  });

  const pump = () => {
    if (closed || res.writableEnded) return;
    if (offset >= slice.length) {
      res.end();
      return;
    }
    const nextEnd = Math.min(offset + chunkSize, slice.length);
    res.write(slice.subarray(offset, nextEnd));
    offset = nextEnd;
    setTimeout(pump, state.slowDelayMs);
  };
  pump();
}

async function handleApiRequest(req, res, scheme) {
  const hostHeader = req.headers.host || "api.bilibili.com";
  let urlObj;
  try {
    urlObj = req.url.startsWith("http://") || req.url.startsWith("https://")
      ? new URL(req.url)
      : new URL(req.url, `${scheme}://${hostHeader}`);
  } catch {
    res.writeHead(400);
    res.end("Bad URL");
    return;
  }

  const host = urlObj.hostname.toLowerCase();
  const pathname = urlObj.pathname;

  if (state.requests.length < 500) {
    state.requests.push({
      ts: Date.now(),
      method: req.method,
      host,
      path: pathname + urlObj.search,
    });
  }

  // Control & inspection endpoints (plain HTTP to proxy)
  if (pathname === "/__mock/health") {
    return sendJson(res, { ok: true, port: PORT });
  }
  if (pathname === "/__mock/stats") {
    return sendJson(res, {
      requestCount: state.requests.length,
      webhooks: state.webhooks,
      qrMode: state.qrMode,
      slowDelayMs: state.slowDelayMs,
    });
  }
  if (pathname === "/__mock/control" && req.method === "POST") {
    const body = JSON.parse((await readBody(req)) || "{}");
    if (typeof body.qrMode === "string") state.qrMode = body.qrMode;
    if (typeof body.slowDelayMs === "number") state.slowDelayMs = body.slowDelayMs;
    if (typeof body.slowChunkBytes === "number") state.slowChunkBytes = body.slowChunkBytes;
    if (body.reset) {
      state.requests = [];
      state.webhooks = [];
      state.qrPollCount = 0;
    }
    return sendJson(res, { ok: true, state: { qrMode: state.qrMode, slowDelayMs: state.slowDelayMs } });
  }

  // Webhook endpoints
  if (pathname.startsWith("/webhook/") || pathname.startsWith("/robot/send")) {
    const raw = await readBody(req);
    state.webhooks.push({ ts: Date.now(), host, path: pathname + urlObj.search, body: raw });
    if (urlObj.searchParams.get("fail") === "1" || pathname.includes("err")) {
      return sendJson(res, { errcode: 310000, errmsg: "mock webhook business error: keywords not matched" });
    }
    return sendJson(res, { errcode: 0, errmsg: "ok", code: 0 });
  }

  // Nav & WBI keys
  if (pathname === "/x/web-interface/nav") {
    const loggedIn = hasValidCookie(req);
    return sendJson(res, {
      code: 0,
      message: "0",
      data: {
        isLogin: loggedIn,
        mid: loggedIn ? 10086 : 0,
        uname: loggedIn ? "E2E测试用户" : "",
        face: loggedIn ? "https://i0.hdslb.com/bfs/archive/mock_cover.jpg" : "",
        vipStatus: loggedIn ? 1 : 0,
        vipType: loggedIn ? 2 : 0,
        vip: {
          status: loggedIn ? 1 : 0,
          type: loggedIn ? 2 : 0,
          label: { text: loggedIn ? "年度大会员" : "" },
        },
        wbi_img: {
          img_url: "https://i0.hdslb.com/bfs/wbi/7cd084941338484aae1ad9425b84077c.png",
          sub_url: "https://i0.hdslb.com/bfs/wbi/4932caff0ff746eab6f01bf08b70ac45.png",
        },
      },
    });
  }

  // QR Login generate
  if (pathname === "/x/passport-login/web/qrcode/generate") {
    state.qrPollCount = 0;
    return sendJson(res, {
      code: 0,
      message: "0",
      data: {
        url: "https://passport.bilibili.com/h5-app/passport/login/scan?navhide=1&qrcode_key=mock_qr_key_001",
        qrcode_key: "mock_qr_key_001",
      },
    });
  }

  // QR Login poll
  if (pathname === "/x/passport-login/web/qrcode/poll") {
    state.qrPollCount++;
    if (state.qrMode === "success") {
      return sendJson(
        res,
        {
          code: 0,
          data: {
            code: 0,
            message: "",
            refresh_token: "mock_refresh_token_e2e",
            url: "https://passport.biligame.com/x/passport-login/web/crossDomain?SESSDATA=valid_e2e_sess&bili_jct=mock_csrf&DedeUserID=10086",
          },
        },
        200,
        {
          "Set-Cookie": [
            "SESSDATA=valid_e2e_sess; Path=/",
            "bili_jct=mock_csrf; Path=/",
            "DedeUserID=10086; Path=/",
          ],
        }
      );
    }
    const codeMap = { waiting: 86101, scanned: 86090, expired: 86038 };
    const qrCode = codeMap[state.qrMode] ?? 86101;
    return sendJson(res, {
      code: 0,
      data: { code: qrCode, message: state.qrMode },
    });
  }

  // Video detail / view / pagelist
  if (pathname === "/x/web-interface/wbi/view/detail") {
    const v = resolveVideoByBvidOrAid(urlObj);
    if (!v) return sendJson(res, { code: -404, message: "啥都木有" });
    return sendJson(res, {
      code: 0,
      data: {
        View: {
          bvid: v.bvid,
          aid: v.aid,
          videos: v.pages.length,
          pic: v.pic,
          title: v.title,
          pubdate: v.pubdate,
          desc: v.desc,
          owner: v.owner,
          pages: v.pages,
        },
      },
    });
  }

  if (pathname === "/x/web-interface/view") {
    const v = resolveVideoByBvidOrAid(urlObj);
    if (!v) return sendJson(res, { code: -404, message: "啥都木有" });
    return sendJson(res, {
      code: 0,
      data: {
        bvid: v.bvid,
        aid: v.aid,
        videos: v.pages.length,
        pic: v.pic,
        title: v.title,
        pubdate: v.pubdate,
        desc: v.desc,
        owner: v.owner,
        pages: v.pages,
      },
    });
  }

  if (pathname === "/x/player/pagelist") {
    const v = resolveVideoByBvidOrAid(urlObj);
    if (!v) return sendJson(res, { code: -404, message: "啥都木有" });
    return sendJson(res, { code: 0, data: v.pages });
  }

  // PlayURL (DASH streams)
  if (pathname === "/x/player/wbi/playurl" || pathname === "/x/player/playurl") {
    const cid = Number(urlObj.searchParams.get("cid") || "100001");
    const loggedIn = hasValidCookie(req);
    const vUrl = `https://cdn.bilivideo.com/mock/video/${cid}.m4s`;
    const aUrl = `https://cdn.bilivideo.com/mock/audio/${cid}.m4s`;

    const videoStreams = [
      ...(loggedIn
        ? [
            {
              id: 112,
              baseUrl: vUrl,
              backupUrl: [vUrl],
              bandwidth: 3000000,
              mimeType: "video/mp4",
              codecs: "avc1.640028",
              codecid: 7,
              width: 1920,
              height: 1080,
            },
            {
              id: 80,
              baseUrl: vUrl,
              backupUrl: [vUrl],
              bandwidth: 1500000,
              mimeType: "video/mp4",
              codecs: "avc1.640028",
              codecid: 7,
              width: 1920,
              height: 1080,
            },
          ]
        : []),
      {
        id: 64,
        baseUrl: vUrl,
        backupUrl: [vUrl],
        bandwidth: 900000,
        mimeType: "video/mp4",
        codecs: "avc1.64001f",
        codecid: 7,
        width: 1280,
        height: 720,
      },
      {
        id: 32,
        baseUrl: vUrl,
        backupUrl: [vUrl],
        bandwidth: 500000,
        mimeType: "video/mp4",
        codecs: "avc1.64001e",
        codecid: 7,
        width: 852,
        height: 480,
      },
      {
        id: 16,
        baseUrl: vUrl,
        backupUrl: [vUrl],
        bandwidth: 250000,
        mimeType: "video/mp4",
        codecs: "avc1.42000a",
        codecid: 7,
        width: 640,
        height: 360,
      },
    ];

    return sendJson(res, {
      code: 0,
      message: "0",
      data: {
        quality: loggedIn ? 80 : 64,
        accept_description: ["高清 1080P+", "高清 1080P", "高清 720P", "清晰 480P", "流畅 360P"],
        accept_quality: [112, 80, 64, 32, 16],
        dash: {
          duration: cid === 200001 ? 24 : 1,
          video: videoStreams,
          audio: [
            {
              id: 30280,
              baseUrl: aUrl,
              backupUrl: [aUrl],
              bandwidth: 128000,
              mimeType: "audio/mp4",
              codecs: "mp4a.40.2",
              codecid: 0,
            },
          ],
        },
      },
    });
  }

  // Player v2 (Subtitles)
  if (pathname === "/x/player/wbi/v2") {
    return sendJson(res, {
      code: 0,
      data: {
        subtitle: {
          subtitles: [
            {
              lan: "zh-CN",
              lan_doc: "中文（简体）",
              subtitle_url: "//i0.hdslb.com/bfs/subtitle/mock_sub.json",
            },
          ],
        },
      },
    });
  }

  // Subtitle JSON
  if (pathname === "/bfs/subtitle/mock_sub.json") {
    return sendJson(res, {
      body: [
        { from: 0.2, to: 1.5, content: "E2E 第一行测试字幕" },
        { from: 1.8, to: 3.2, content: "E2E 第二行测试字幕" },
      ],
    });
  }

  // Danmaku deflate XML
  if (pathname === "/x/v1/dm/list.so") {
    res.writeHead(200, {
      "Content-Type": "text/xml",
      "Content-Length": String(DANMAKU_BYTES.length),
    });
    res.end(DANMAKU_BYTES);
    return;
  }

  // Cover image
  if (pathname === "/bfs/archive/mock_cover.jpg") {
    res.writeHead(200, {
      "Content-Type": "image/jpeg",
      "Content-Length": String(VALID_TINY_JPEG.length),
    });
    res.end(VALID_TINY_JPEG);
    return;
  }

  // UP Space search (for batchDownload.config tests)
  if (pathname === "/x/space/wbi/arc/search") {
    const vlist = [VIDEOS.BV1E2E000003, VIDEOS.BV1E2E000001].map((v) => ({
      aid: v.aid,
      bvid: v.bvid,
      title: v.title,
      author: v.owner.name,
      mid: v.owner.mid,
      pic: v.pic,
      created: v.pubdate,
      description: v.desc,
      length: "00:01",
    }));
    return sendJson(res, {
      code: 0,
      data: {
        list: { vlist },
        page: { pn: 1, ps: 30, count: vlist.length },
      },
    });
  }

  // CDN Media streams
  const mediaMatch = /^\/mock\/(video|audio)\/(\d+)\.m4s$/.exec(pathname);
  if (mediaMatch) {
    const kind = mediaMatch[1];
    const cid = Number(mediaMatch[2]);
    const isSlow = cid === 200001;
    const buf =
      kind === "video"
        ? isSlow
          ? SLOW_VIDEO_M4S
          : FAST_VIDEO_M4S
        : isSlow
          ? SLOW_AUDIO_M4S
          : FAST_AUDIO_M4S;
    return serveMediaWithRange(
      req,
      res,
      buf,
      `"mock-v1-${kind}-${cid}"`,
      kind === "video" ? "video/mp4" : "audio/mp4",
      isSlow
    );
  }

  return sendJson(res, { code: -404, message: `Mock route not found: ${host}${pathname}` }, 404);
}

// 1. Internal HTTPS server for decrypted CONNECT tunnels
const { key, cert } = generateSelfSignedCert();
const internalHttps = https.createServer({ key, cert }, (req, res) => {
  void handleApiRequest(req, res, "https");
});

await new Promise((resolve) => internalHttps.listen(0, "127.0.0.1", resolve));
const httpsPort = internalHttps.address().port;

// 2. Outer HTTP proxy server (handles plain HTTP + HTTPS CONNECT tunneling)
const proxyServer = http.createServer((req, res) => {
  void handleApiRequest(req, res, "http");
});

proxyServer.on("connect", (req, clientSocket, head) => {
  const upstream = net.connect(httpsPort, "127.0.0.1", () => {
    clientSocket.write("HTTP/1.1 200 Connection Established\r\n\r\n");
    if (head && head.length > 0) upstream.write(head);
    upstream.pipe(clientSocket);
    clientSocket.pipe(upstream);
  });
  upstream.on("error", () => clientSocket.destroy());
  clientSocket.on("error", () => upstream.destroy());
});

proxyServer.listen(PORT, HOST, () => {
  console.log(`MOCK_PROXY_READY http://${HOST}:${PORT}`);
});

process.on("SIGTERM", () => {
  proxyServer.close();
  internalHttps.close();
  process.exit(0);
});
process.on("SIGINT", () => {
  proxyServer.close();
  internalHttps.close();
  process.exit(0);
});
