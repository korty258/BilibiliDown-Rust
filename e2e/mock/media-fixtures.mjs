import zlib from "node:zlib";

// Pure-JS valid minimal ISO BMFF (MP4/M4S) fixture builder for H.264 video + AAC-LC audio,
// plus a valid 1x1 JPEG cover and Bilibili deflate-compressed XML danmaku.

function u32(v) {
  const b = Buffer.alloc(4);
  b.writeUInt32BE(v >>> 0, 0);
  return b;
}

function u16(v) {
  const b = Buffer.alloc(2);
  b.writeUInt16BE(v & 0xffff, 0);
  return b;
}

function box(type, ...parts) {
  const body = Buffer.concat(parts);
  return Buffer.concat([u32(8 + body.length), Buffer.from(type, "ascii"), body]);
}

function fullBox(type, version, flags, ...parts) {
  const vf = Buffer.alloc(4);
  vf[0] = version & 0xff;
  vf[1] = (flags >> 16) & 0xff;
  vf[2] = (flags >> 8) & 0xff;
  vf[3] = flags & 0xff;
  return box(type, vf, ...parts);
}

const UNITY_MATRIX = Buffer.from([
  0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0,
  0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0,
  0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00,
]);

function buildSingleTrackMp4({
  handlerType,
  timescale,
  sampleDuration,
  sampleEntryBox,
  samples,
  isVideo,
  width = 0,
  height = 0,
}) {
  const totalDuration = sampleDuration * samples.length;
  const ftyp = box(
    "ftyp",
    Buffer.from("iso5", "ascii"),
    u32(0x200),
    Buffer.from("iso5iso6mp41", "ascii")
  );

  const mvhd = fullBox(
    "mvhd",
    0,
    0,
    u32(0), // creation_time
    u32(0), // modification_time
    u32(timescale),
    u32(totalDuration),
    u32(0x00010000), // rate 1.0
    u16(0x0100), // volume 1.0
    Buffer.alloc(10), // reserved
    UNITY_MATRIX,
    Buffer.alloc(24), // pre_defined
    u32(2) // next_track_ID
  );

  const tkhd = fullBox(
    "tkhd",
    0,
    3, // track_enabled | track_in_movie
    u32(0),
    u32(0),
    u32(1), // track_ID
    u32(0),
    u32(totalDuration),
    Buffer.alloc(8),
    u16(0),
    u16(0),
    u16(isVideo ? 0 : 0x0100),
    u16(0),
    UNITY_MATRIX,
    u32((width & 0xffff) << 16),
    u32((height & 0xffff) << 16)
  );

  const mdhd = fullBox(
    "mdhd",
    0,
    0,
    u32(0),
    u32(0),
    u32(timescale),
    u32(totalDuration),
    u16(0x55c4), // und
    u16(0)
  );

  const hdlr = fullBox(
    "hdlr",
    0,
    0,
    u32(0),
    Buffer.from(handlerType, "ascii"),
    Buffer.alloc(12),
    Buffer.from(isVideo ? "VideoHandler\0" : "SoundHandler\0", "ascii")
  );

  const mediaHeader = isVideo
    ? fullBox("vmhd", 0, 1, Buffer.alloc(8))
    : fullBox("smhd", 0, 0, Buffer.alloc(4));

  const dref = fullBox("dref", 0, 0, u32(1), fullBox("url ", 0, 1));
  const dinf = box("dinf", dref);

  const stsd = fullBox("stsd", 0, 0, u32(1), sampleEntryBox);
  const stts = fullBox("stts", 0, 0, u32(1), u32(samples.length), u32(sampleDuration));
  const stsc = fullBox("stsc", 0, 0, u32(1), u32(1), u32(samples.length), u32(1));
  const stsz = fullBox(
    "stsz",
    0,
    0,
    u32(0),
    u32(samples.length),
    ...samples.map((s) => u32(s.length))
  );
  const stss = isVideo
    ? fullBox("stss", 0, 0, u32(samples.length), ...samples.map((_, i) => u32(i + 1)))
    : Buffer.alloc(0);

  // Build once with placeholder chunk offset 0, then patch to exact mdat payload offset
  const makeMoov = (chunkOffset) => {
    const stco = fullBox("stco", 0, 0, u32(1), u32(chunkOffset));
    const stbl = box("stbl", stsd, stts, stss, stsc, stsz, stco);
    const minf = box("minf", mediaHeader, dinf, stbl);
    const mdia = box("mdia", mdhd, hdlr, minf);
    const trak = box("trak", tkhd, mdia);
    return box("moov", mvhd, trak);
  };

  const moovPlaceholder = makeMoov(0);
  const mdatPayloadOffset = ftyp.length + moovPlaceholder.length + 8;
  const moov = makeMoov(mdatPayloadOffset);
  const mdat = box("mdat", ...samples);
  return Buffer.concat([ftyp, moov, mdat]);
}

class BitWriter {
  constructor() {
    this.bytes = [];
    this.cur = 0;
    this.bits = 0;
  }
  bit(b) {
    this.cur = (this.cur << 1) | (b & 1);
    this.bits++;
    if (this.bits === 8) {
      this.bytes.push(this.cur);
      this.cur = 0;
      this.bits = 0;
    }
  }
  u(val, n) {
    for (let i = n - 1; i >= 0; i--) this.bit((val >>> i) & 1);
  }
  ue(val) {
    const code = val + 1;
    const len = Math.floor(Math.log2(code));
    for (let i = 0; i < len; i++) this.bit(0);
    this.u(code, len + 1);
  }
  se(val) {
    this.ue(val <= 0 ? -2 * val : 2 * val - 1);
  }
  alignZero() {
    while (this.bits !== 0) this.bit(0);
  }
  rbspStop() {
    this.bit(1);
    this.alignZero();
  }
  toNal(nalHeader) {
    const rbsp = this.bytes;
    const out = [nalHeader];
    let zeros = 0;
    for (const b of rbsp) {
      if (zeros === 2 && b <= 3) {
        out.push(0x03);
        zeros = 0;
      }
      out.push(b);
      zeros = b === 0 ? zeros + 1 : 0;
    }
    return Buffer.from(out);
  }
}

export function buildValidH264VideoM4s(frameCount = 25) {
  // Spec-compliant H.264 Baseline Profile 16x16 SPS + PPS + I_PCM black frame
  const spsBw = new BitWriter();
  spsBw.u(66, 8); // profile_idc = Baseline
  spsBw.u(0xc0, 8); // constraint_set0_flag=1, constraint_set1_flag=1
  spsBw.u(10, 8); // level_idc = 1.0
  spsBw.ue(0); // seq_parameter_set_id
  spsBw.ue(0); // log2_max_frame_num_minus4
  spsBw.ue(2); // pic_order_cnt_type = 2
  spsBw.ue(0); // max_num_ref_frames
  spsBw.bit(0); // gaps_in_frame_num_value_allowed_flag
  spsBw.ue(0); // pic_width_in_mbs_minus1 (16px)
  spsBw.ue(0); // pic_height_in_map_units_minus1 (16px)
  spsBw.bit(1); // frame_mbs_only_flag
  spsBw.bit(0); // direct_8x8_inference_flag
  spsBw.bit(0); // frame_cropping_flag
  spsBw.bit(0); // vui_parameters_present_flag
  spsBw.rbspStop();
  const sps = spsBw.toNal(0x67);

  const ppsBw = new BitWriter();
  ppsBw.ue(0); // pic_parameter_set_id
  ppsBw.ue(0); // seq_parameter_set_id
  ppsBw.bit(0); // entropy_coding_mode_flag (CAVLC)
  ppsBw.bit(0); // bottom_field_pic_order_in_frame_present_flag
  ppsBw.ue(0); // num_slice_groups_minus1
  ppsBw.ue(0); // num_ref_idx_l0_default_active_minus1
  ppsBw.ue(0); // num_ref_idx_l1_default_active_minus1
  ppsBw.bit(0); // weighted_pred_flag
  ppsBw.u(0, 2); // weighted_bipred_idc
  ppsBw.se(0); // pic_init_qp_minus26
  ppsBw.se(0); // pic_init_qs_minus26
  ppsBw.se(0); // chroma_qp_index_offset
  ppsBw.bit(0); // deblocking_filter_control_present_flag
  ppsBw.bit(0); // constrained_intra_pred_flag
  ppsBw.bit(0); // redundant_pic_cnt_present_flag
  ppsBw.rbspStop();
  const pps = ppsBw.toNal(0x68);

  const idrBw = new BitWriter();
  idrBw.ue(0); // first_mb_in_slice
  idrBw.ue(7); // slice_type = I (all I)
  idrBw.ue(0); // pic_parameter_set_id
  idrBw.u(0, 4); // frame_num (4 bits since log2_max_frame_num_minus4=0)
  idrBw.ue(0); // idr_pic_id
  idrBw.bit(0); // no_output_of_prior_pics_flag
  idrBw.bit(0); // long_term_reference_flag
  idrBw.se(0); // slice_qp_delta
  idrBw.ue(25); // mb_type = I_PCM (25)
  idrBw.alignZero();
  for (let i = 0; i < 256; i++) idrBw.u(0x10, 8); // Y (16x16 black)
  for (let i = 0; i < 64; i++) idrBw.u(0x80, 8); // Cb (8x8 neutral)
  for (let i = 0; i < 64; i++) idrBw.u(0x80, 8); // Cr (8x8 neutral)
  idrBw.rbspStop();
  const idr = idrBw.toNal(0x65);

  const avccPayload = Buffer.concat([
    Buffer.from([
      0x01, // configurationVersion
      sps[1], // AVCProfileIndication
      sps[2], // profile_compatibility
      sps[3], // AVCLevelIndication
      0xff, // lengthSizeMinusOne = 3 (4-byte NAL length)
      0xe1, // numOfSequenceParameterSets = 1
    ]),
    u16(sps.length),
    sps,
    Buffer.from([0x01]), // numOfPictureParameterSets = 1
    u16(pps.length),
    pps,
  ]);
  const avcC = box("avcC", avccPayload);

  const avc1 = box(
    "avc1",
    Buffer.alloc(6), // reserved
    u16(1), // data_reference_index
    Buffer.alloc(16), // pre_defined + reserved
    u16(16), // width
    u16(16), // height
    u32(0x00480000), // horizresolution 72 dpi
    u32(0x00480000), // vertresolution 72 dpi
    u32(0), // reserved
    u16(1), // frame_count
    Buffer.alloc(32), // compressorname
    u16(0x0018), // depth 24
    u16(0xffff), // pre_defined -1
    avcC
  );

  // AVCC format sample: 4-byte length prefix + IDR NAL unit
  const avccSample = Buffer.concat([u32(idr.length), idr]);
  const samples = Array.from({ length: frameCount }, () => avccSample);

  return buildSingleTrackMp4({
    handlerType: "vide",
    timescale: 25,
    sampleDuration: 1,
    sampleEntryBox: avc1,
    samples,
    isVideo: true,
    width: 16,
    height: 16,
  });
}

export function buildValidAacAudioM4s(frameCount = 44) {
  // Valid AAC-LC 44100 Hz mono silent raw frame (6 bytes)
  const aacFrame = Buffer.from("211004608c1c", "hex");
  // AudioSpecificConfig: AAC-LC (2), 44100Hz (4), mono (1) => 0x12 0x08
  const esdsPayload = Buffer.from([
    0x03, 0x19, // ES_Descriptor, len 25
    0x00, 0x01, // ES_ID = 1
    0x00, // flags
    0x04, 0x11, // DecoderConfigDescriptor, len 17
    0x40, // objectTypeIndication = Audio ISO/IEC 14496-3 (AAC)
    0x15, // streamType = audio (5<<2 | 1)
    0x00, 0x00, 0x00, // bufferSizeDB
    0x00, 0x01, 0xf4, 0x00, // maxBitrate 128000
    0x00, 0x01, 0xf4, 0x00, // avgBitrate 128000
    0x05, 0x02, 0x12, 0x08, // DecoderSpecificInfo: AAC-LC 44.1kHz mono
    0x06, 0x01, 0x02, // SLConfigDescriptor
  ]);
  const esds = fullBox("esds", 0, 0, esdsPayload);

  const mp4a = box(
    "mp4a",
    Buffer.alloc(6), // reserved
    u16(1), // data_reference_index
    Buffer.alloc(8), // reserved
    u16(1), // channelcount = 1
    u16(16), // samplesize = 16
    u16(0), // pre_defined
    u16(0), // reserved
    u32(44100 << 16), // samplerate 44100.0
    esds
  );

  const samples = Array.from({ length: frameCount }, () => aacFrame);

  return buildSingleTrackMp4({
    handlerType: "soun",
    timescale: 44100,
    sampleDuration: 1024,
    sampleEntryBox: mp4a,
    samples,
    isVideo: false,
  });
}

// Valid minimal 1x1 JPEG image (160 bytes)
export const VALID_TINY_JPEG = Buffer.from(
  "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAP//////////////////////////////////////////////////////////////////////////////////////wgALCAABAAEBAREA/8QAFBABAAAAAAAAAAAAAAAAAAAAAP/aAAgBAQABPxA=",
  "base64"
);

export function buildDanmakuDeflateXml() {
  const xml = `<?xml version="1.0" encoding="UTF-8"?><i><chatserver>chat.bilibili.com</chatserver><chatid>100001</chatid><d p="1.50000,1,25,16777215,1735000000,0,abcd1234,10001,10">E2E 离线测试弹幕第一条</d><d p="3.20000,5,25,16711680,1735000001,0,abcd5678,10002,10">顶部测试弹幕</d></i>`;
  return zlib.deflateRawSync(Buffer.from(xml, "utf8"));
}
