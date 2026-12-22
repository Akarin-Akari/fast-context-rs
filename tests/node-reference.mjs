// Run with Node from the Rust project. No HTTP, credentials or npm install.
import { readFileSync, writeFileSync } from "node:fs";
import { runInNewContext } from "node:vm";
import assert from "node:assert/strict";
import { ProtobufEncoder, connectFrameEncode, connectFrameDecode, extractStrings } from "../../fast-context-mcp/src/protobuf.mjs";

const src = readFileSync(new URL("../../fast-context-mcp/src/core.mjs", import.meta.url), "utf8");
const functions = ["fetchJwt", "checkRateLimit", "_buildMetadata", "_buildChatMessage", "_buildRequest"];
const code = functions.map(name => {
  const start = src.search(new RegExp("^((async )?function )" + name + "\\(", "m"));
  assert(start >= 0, name);
  return src.slice(start, src.indexOf("\n}", start) + 2);
}).join("\n");
const data = {};
const ctx = {
  Buffer, ProtobufEncoder, extractStrings, AUTH_BASE:"", API_BASE:"",
  platform:()=> "darwin", arch:()=> "arm64", release:()=> "test",
  osVersion:()=> "test", hostname:()=> "fixture", cpus:()=>[], totalmem:()=>1024,
  _unaryRequest(url, body, gzip) {
    data[url.slice(1)] = body;
    assert.equal(gzip, url !== "/GetUserJwt");
    return new ProtobufEncoder().writeString(1,"eyJ.fake.jwt").toBuffer();
  }
};
const constants = src.match(/^const WS_.*$/gm).join("\n");
ctx.process = {env:{}};
// Retrieve the original builders without importing unrelated npm modules.
const api = runInNewContext(constants + "\n" + code + "\n({" + functions.join(",") + "})", ctx);
const key = "fixture-key";
const jwt = await api.fetchJwt(key);
assert(await api.checkRateLimit(key,jwt));
data.stream = api._buildRequest(key,jwt,[
  {role:5,content:"system"}, {role:1,content:"查找🐈".repeat(20)},
  {role:2,content:"",tool_call_id:"id",tool_name:"restricted_exec",tool_args_json:"{}"},
  {role:4,content:"ok",ref_call_id:"id"}
],"[]");
data.plain = connectFrameEncode(data.stream,false);
data.gzip = connectFrameEncode(data.stream,true);
if (process.argv[2]) {
  const frames = connectFrameDecode(readFileSync(process.argv[2]));
  assert.deepEqual(frames,[data.stream]);
} else {
  for(const [name, bytes] of Object.entries(data))
    writeFileSync(new URL("./fixtures/"+name+".bin",import.meta.url),bytes);
}
