import { AppBridge, PostMessageTransport } from "@modelcontextprotocol/ext-apps/app-bridge";

const iframe = document.querySelector('iframe');
const bridge = new AppBridge(null, { name: "local-lab", version: "1.0" },
  { updateModelContext: { image: {} } });
window.framesSeen = [];
bridge.oninitialized = () => { window.ready = true; };
bridge.onupdatemodelcontext = async ({content}) => {
  if (content?.length !== 1 || content[0].type !== "image") throw Error("Expected one PNG");
  window.framesSeen.push(content[0]);
  return {};
};
const target = iframe.contentWindow;
window.connected = bridge.connect(new PostMessageTransport(target, target));
window.deliver = async ({run,data}) => {
  await bridge.sendToolInput({arguments:{run}});
  await bridge.sendToolResult(data);
};
