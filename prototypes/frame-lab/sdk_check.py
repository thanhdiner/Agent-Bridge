"""Exercise the unmodified Python MCP progress callback and the final-result control."""
import asyncio
import importlib.metadata
import json
import time
import uuid

from mcp import ClientSession
from mcp.client.streamable_http import streamable_http_client


async def main():
    print("Python SDK", importlib.metadata.version("mcp"))
    async with streamable_http_client("http://127.0.0.1:18763/mcp") as (read, write, _):
        async with ClientSession(read, write) as session:
            info = await session.initialize()
            names = [t.name for t in (await session.list_tools()).tools]
            print("protocol", info.protocolVersion, "tools", names)
            assert len(names) == 5
            events = []

            async def receive(*args, **kwargs):
                values = json.dumps([args,kwargs],default=str)
                row = dict(ms=round(1000*(time.perf_counter()-start),2),
                           positional=len(args), keys=list(kwargs),
                           containsPNG="iVBOR" in values, size=len(values))
                print("progress",row,flush=True)
                events.append(row)

            start = time.perf_counter()
            run = "SDK"+uuid.uuid4().hex[:10]
            print("run",run)
            result = await session.call_tool("lab_stream", {"run":run,"mode":"image"},
                                             progress_callback=receive)
            assert not result.isError and result.content[0].text=="END" and len(events)==3
            print("final_ms",round(1000*(time.perf_counter()-start),2),
                  "progress_with_png",sum(e["containsPNG"] for e in events))
            control = await session.call_tool("lab_observe", {"run":run+"batch"})
            assert [block.type for block in control.content]==["image"]*3
            print("final image blocks",len(control.content))

if __name__ == "__main__":
    asyncio.run(main())
