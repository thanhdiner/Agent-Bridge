// Third-party host control. Do not reconstruct or decode the answer here.
const {Client}=require('@modelcontextprotocol/sdk/client/index.js');
const {StreamableHTTPClientTransport}=require('@modelcontextprotocol/sdk/client/streamableHttp.js');
const fs=require('node:fs');
const assert=require('node:assert/strict');
const path=require('node:path');
const run=process.argv[2];
assert(/^[a-zA-Z0-9]{8,48}$/.test(run));
const dir=path.join("evidence",run);
fs.mkdirSync(dir,{recursive:true});
let start=performance.now();
function note(event,data={}){
  const row=JSON.stringify({event,ms:Math.round((performance.now()-start)*100)/100,...data});
  fs.appendFileSync(path.join(dir,'client.jsonl'),row+'\n');
  console.log(row);
}
async function main(){
  const client=new Client({name:"video-lab-js",version:"0.1"},{capabilities:{}});
  const transport=new StreamableHTTPClientTransport(new URL(process.argv[3]));
  try{
    await client.connect(transport);
    assert.equal((await client.listTools()).tools.length,6);
    let images=0, events=0;
    start=performance.now();
    note("call",{name:"video_stream"});
    const result=await client.callTool({name:"video_stream",arguments:{run,fps:Number(process.argv[4])}},undefined,{
      timeout:100000,
      onprogress(p){
        ++events;
        const block=p._meta?.["video-lab.local/image"];
        if(block?.type==="image"){
          images++;
          fs.writeFileSync(path.join(dir,p.progress+".png"),Buffer.from(block.data,'base64'));
        }
        note("progress",{keys:Object.keys(p),index:p.progress,images});
      }
    });
    note("final",{events,images,content:result.content});
    assert.equal(events,2*Number(process.argv[4]));
    assert.equal(images,events);assert.deepEqual(result.content,[{type:"text",text:"END"}]);
  }finally{
    await client.close();
  }
}
main().catch(e=>{console.error(e);process.exitCode=1});

