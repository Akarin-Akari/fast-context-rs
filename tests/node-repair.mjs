// Run from the Rust checkout with the upstream checkout next to it.
import { _parseToolCall } from "../../fast-context-mcp/src/core.mjs";
import { salvageSearchEvidence } from "../../fast-context-mcp/src/response-repair.mjs";
import { mkdtempSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
const root = mkdtempSync(join(tmpdir(), "fc-parity-"));
try {
  writeFileSync(join(root, "orchestrator.py"), "pass");
  const prefix = "[TOOL_CALLS]restricted_exec[ARGS]";
  const calls = [
    'plan'+prefix+'{"command1":{"type":"rg","pattern":"EventHandler","path":"/codebase",exclude":[],}}',
    prefix+'{command1:{type:"rg",pattern:"dispatch",path:"/codebase"}}',
    prefix+'{"command1":{"type":"readfile","file":"/codebase/orchestrator.py","start_line":4,"end_line":9}',
    prefix+'{"command1":{"type":"rg","pattern":"EventType","path":"/codebase"}, "command2":{',
    prefix+'{"command1":{"type":"readfile","file":"/codebase/orchestrator.py","start_line":4,"end_line":9',
  ];
  const raw = [
    '"type":"readfile","file":"/codebase/orchestrator.py","start_line":4,"end_line":9, "pattern":"PROTONET_LOG"',
    'See /codebase/orchestrator.py; /codebase/orchestrator.py',
    '"file":"/codebase/../../etc/passwd"',
  ];
  console.log(JSON.stringify({
    calls: calls.map(input=>[input,_parseToolCall(input)]),
    raw: raw.map(input=>{
      const r=salvageSearchEvidence(input,root);
      return [input,r.files.map(f=>[f.path,f.ranges]),r.rg_patterns];
    }),
  },null,2));
} finally { rmSync(root,{recursive:true,force:true}); }
