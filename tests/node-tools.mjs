// Offline reference capture only. The upstream rgAsync invokes bundled ripgrep.
import {ToolExecutor} from "../../fast-context-mcp/src/executor.mjs";
import {mkdirSync,writeFileSync,utimesSync,mkdtempSync} from "node:fs";
import {join} from "node:path";
import {tmpdir} from "node:os";
const root=mkdtempSync(join(tmpdir(),"fc-ref-"));
const files={"src/a.rs":"One\r\nfind 猫\nfind "+ "好".repeat(280)+"\n","src/b.txt":"find\n",".hidden":"find","ignored.rs":"find",".gitignore":"ignored.rs\n","many":"find\n".repeat(65),"empty":"","huge":"x".repeat(5000),"unicode":"猫🐈".repeat(110),"src/binary":"\0find\n"};
mkdirSync(join(root,".git"));
for(let i=0;i<105;i++) files["bulk/"+String(i).padStart(3,"0")]="";
for(const [name,body] of Object.entries(files)){
 const p=join(root,name);mkdirSync(join(p,".."),{recursive:true});writeFileSync(p,body);utimesSync(p,1700000000,1700000000);
}
const executor=new ToolExecutor(root);
const cases=[];
async function check(type,opts={},path="/codebase"){
 const cmd={type,path,...opts};cases.push([cmd,Buffer.from(await executor.execCommandAsync(cmd)).toString("utf8")]);
}
for(const pattern of ["find","(?i)one","absent","^find .*"])await check("rg",{pattern,include:["*.rs"],exclude:["ignored.rs"]});
await check("rg",{pattern:"猫"},"src");
await check("rg",{pattern:"find"},"many");
await check("rg",{pattern:"find",exclude:["many","*.txt"]});
for(const file of ["src/a.rs","many","huge","unicode","empty","missing","../escape","/etc/passwd","/codebase/../bad"])await check("readfile",{file});
await check("readfile",{file:"src/a.rs",start_line:2,end_line:3});
for(const levels of [1,2])await check("tree",{levels});
await check("tree",{},"/codebase/src");
await check("ls",{all:true});await check("ls",{},"bulk");
await check("ls",{long_format:true},"src");
for(const pattern of ["*.rs","**/*.rs","**/a.?s","**","*","nope"])await check("glob",{pattern});
await check("glob",{pattern:"*",type_filter:"directory"});
const batch={command2:{type:"ls",path:"src"},command10:{type:"readfile",file:"empty"}};
writeFileSync(process.argv[2] || "tests/fixtures/tools.json",JSON.stringify({files,cases,batch,output:await executor.execToolCallAsync(batch)},null,2));
