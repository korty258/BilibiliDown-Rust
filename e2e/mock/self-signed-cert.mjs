import crypto from "node:crypto";

// Minimal ASN.1 DER encoder to generate an ephemeral X.509 v3 self-signed
// RSA-SHA256 certificate with SANs for offline HTTPS mock testing (zero deps).

function derLen(len) {
  if (len < 0x80) return Buffer.from([len]);
  const bytes = [];
  let n = len;
  while (n > 0) {
    bytes.unshift(n & 0xff);
    n >>= 8;
  }
  return Buffer.from([0x80 | bytes.length, ...bytes]);
}

function derTag(tag, content) {
  const buf = Buffer.isBuffer(content) ? content : Buffer.concat(content);
  return Buffer.concat([Buffer.from([tag]), derLen(buf.length), buf]);
}

function derSeq(items) {
  return derTag(0x30, items);
}

function derSet(items) {
  return derTag(0x31, items);
}

function derInt(bufOrNum) {
  let b =
    typeof bufOrNum === "number"
      ? Buffer.from(
          bufOrNum.toString(16).padStart(
            bufOrNum.toString(16).length % 2 === 0
              ? bufOrNum.toString(16).length
              : bufOrNum.toString(16).length + 1,
            "0"
          ),
          "hex"
        )
      : Buffer.from(bufOrNum);
  while (b.length > 1 && b[0] === 0 && (b[1] & 0x80) === 0) {
    b = b.subarray(1);
  }
  if (b[0] & 0x80) {
    b = Buffer.concat([Buffer.from([0x00]), b]);
  }
  return derTag(0x02, b);
}

function derOid(oidStr) {
  const parts = oidStr.split(".").map(Number);
  const out = [parts[0] * 40 + parts[1]];
  for (let i = 2; i < parts.length; i++) {
    let val = parts[i];
    const enc = [val & 0x7f];
    val >>= 7;
    while (val > 0) {
      enc.unshift((val & 0x7f) | 0x80);
      val >>= 7;
    }
    out.push(...enc);
  }
  return derTag(0x06, Buffer.from(out));
}

function derBitString(buf) {
  return derTag(0x03, Buffer.concat([Buffer.from([0x00]), buf]));
}

function derOctetString(buf) {
  return derTag(0x04, buf);
}

function derUtf8(str) {
  return derTag(0x0c, Buffer.from(str, "utf8"));
}

function derUtcTime(date) {
  const pad = (n) => String(n).padStart(2, "0");
  const s =
    String(date.getUTCFullYear()).slice(-2) +
    pad(date.getUTCMonth() + 1) +
    pad(date.getUTCDate()) +
    pad(date.getUTCHours()) +
    pad(date.getUTCMinutes()) +
    pad(date.getUTCSeconds()) +
    "Z";
  return derTag(0x17, Buffer.from(s, "ascii"));
}

function derContext(tagNum, inner, constructed = true) {
  return derTag((constructed ? 0xa0 : 0x80) | tagNum, inner);
}

function derName(cn) {
  return derSeq([derSet([derSeq([derOid("2.5.4.3"), derUtf8(cn)])])]);
}

function pemWrap(label, derBuf) {
  const b64 = derBuf.toString("base64").match(/.{1,64}/g).join("\n");
  return `-----BEGIN ${label}-----\n${b64}\n-----END ${label}-----\n`;
}

export function generateSelfSignedCert({
  commonName = "BilibiliDown Mock Proxy",
  dnsNames = [
    "localhost",
    "*.bilibili.com",
    "bilibili.com",
    "*.bilivideo.com",
    "*.hdslb.com",
    "oapi.dingtalk.com",
  ],
  ipAddresses = ["127.0.0.1"],
} = {}) {
  const { privateKey, publicKey } = crypto.generateKeyPairSync("rsa", {
    modulusLength: 2048,
  });

  const spkiDer = publicKey.export({ type: "spki", format: "der" });
  const keyPem = privateKey.export({ type: "pkcs8", format: "pem" });

  const sha256WithRsaAlg = derSeq([
    derOid("1.2.840.113549.1.1.11"),
    Buffer.from([0x05, 0x00]), // NULL
  ]);

  const serial = crypto.randomBytes(8);
  serial[0] &= 0x7f;
  if (serial[0] === 0) serial[0] = 1;

  const now = new Date(Date.now() - 5 * 60 * 1000);
  const later = new Date(Date.now() + 365 * 24 * 3600 * 1000);

  const sanItems = [
    ...dnsNames.map((d) => derTag(0x82, Buffer.from(d, "ascii"))),
    ...ipAddresses.map((ip) =>
      derTag(0x87, Buffer.from(ip.split(".").map(Number)))
    ),
  ];
  const sanExt = derSeq([
    derOid("2.5.29.17"),
    derOctetString(derSeq(sanItems)),
  ]);
  const basicConstraintsExt = derSeq([
    derOid("2.5.29.19"),
    Buffer.from([0x01, 0x01, 0xff]), // critical = TRUE
    derOctetString(derSeq([Buffer.from([0x01, 0x01, 0x00])])), // CA=FALSE
  ]);

  const tbs = derSeq([
    derContext(0, derInt(2)), // v3
    derInt(serial),
    sha256WithRsaAlg,
    derName(commonName),
    derSeq([derUtcTime(now), derUtcTime(later)]),
    derName(commonName),
    spkiDer,
    derContext(3, derSeq([basicConstraintsExt, sanExt])),
  ]);

  const sig = crypto.sign("sha256", tbs, privateKey);
  const certDer = derSeq([tbs, sha256WithRsaAlg, derBitString(sig)]);

  return {
    key: keyPem,
    cert: pemWrap("CERTIFICATE", certDer),
  };
}
