// Offline test host only. It never calls video_ack.
import { AppBridge, PostMessageTransport } from "@modelcontextprotocol/ext-apps/app-bridge";
const target = document.querySelector("iframe").contentWindow;
const bridge = new AppBridge(null, {name:"offline-test",version:"1"},
  {updateModelContext:{image:{}}});
window.updates = [];
bridge.oninitialized = () => { window.ready = true; };
bridge.onupdatemodelcontext = async ({content}) => {
  if (!content.every(x=>x.type==="image" && x.mimeType==="image/png"))
    throw Error("Unexpected context");
  window.updates.push(content);
  return {};
};
window.connected = bridge.connect(new PostMessageTransport(target,target));
window.deliver = async ({args,data})=>{
  await bridge.sendToolInput({arguments:args});
  await bridge.sendToolResult(data);
};