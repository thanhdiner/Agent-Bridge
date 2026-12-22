# AgentBridge Video Lab

This experimental MCP server runs separately from AgentBridge. No desktop input, production credentials, or Shared settings. The only source is a private 480×180 offline Chrome page. Each PNG is a real Chrome screenshot with a newly generated four-character code. A capture runs for 2 seconds at 5 or 10 FPS. The server waits another 16 seconds by default to allow an independent model ACK. It retains the synthetic screenshots and a local JSONL log in the log directory.

## Run on Windows

Install Chrome, Python 3.12 and the Playwright and PyInstaller versions from ../frame-lab/requirements.txt. Run ./build.ps1 in PowerShell. Keep the generated VideoLab directory intact. From artifacts/video-lab run the following command.

    ./VideoLab/VideoLab.exe --log events.jsonl --hold 16

The default endpoint is http://127.0.0.1:18774/mcp. Use a dedicated private MCP tunnel for remote testing. No built-in authentication. Do not expose this server directly to untrusted clients. The widget additionally needs a browser-reachable SSE endpoint under --origin with the same --path and a permitted connect domain. An MCP-only tunnel does not supply browser access. The widget source is monitor.html.

## Protocol

- video_pack takes run, layout ("sheet" or "blocks") and live (boolean). With live=false the widget receives ten synthetic PNGs in tool-result metadata. Both modes display the same 2-column, 5-row preview. The widget emits one ui/update-model-context request, with either one 980×940 PNG or ten image blocks in capture order. No text answers are sent.
- With live=true, open video_pack first, then call video_stream at 5 FPS with the same run. The widget sends the context request when frame 10 arrives, without waiting for END. Use a fresh run per trial. A widget_reply event is a browser report only and may be absent if the receipt request fails. It is never scored as a model ACK.
- video_burst returns 2–10 images in the tool result for comparison.

### Evidence and timing

Keep the random codes and screenshots out of all prompts. Ask for the ten codes in frame order and one video_ack with the same run. Use ???? for missing positions and skip ACK if no images are visible. For live trials request ACK while the stream is running if supported, with no user-supplied hints. A queued follow-up processed after END cannot establish live perception.

Compare ack.elapsedMs against frame.ms for the first and last frame in events.jsonl. afterLastMs is the time from completion of the final capture to receipt of the model answer at the server. This upper bound includes network, user turn delay, scheduling and generation. The model's internal read time is unavailable. arrivedBeforeEnd reports timing independently of correctness. beforeFinal also requires an exact match. Count the call events for the full run including any viewer setup.

### Offline packing controls

Bundle pack_host.js with esbuild and the sibling frame-lab Node dependencies. Run python pack_check.py path/to/pack.js output-directory with Chrome, Playwright and Pillow installed. A sandboxed synthetic page sends images to an offline SDK AppBridge. For the open-feed fixtures the test supplies SSE messages in memory and verifies delivery before closing the feed. It compares every tile pixel or every image block with the original inputs. No ChatGPT model or external endpoint participates.

- video_stream emits progress only with a client-supplied progressToken. PNGs are carried in the experimental params._meta["video-lab.local/image"] extension. END contains no images or codes. Without a token the monitor can still receive frames via its own EventSource.
- video_monitor opens a separate browser SSE feed before video_stream. Use the same run ID. context=false displays only. context=true additionally requests ui/update-model-context per image. The status counts host replies, which do not prove model perception.
- video_ack compares one ordered code array per run. Use ???? for unseen positions. A correct complete ACK before the server marks the final response is required for the live-model criterion. A late answer cannot establish when the images were read. Absence of a concurrent ACK is inconclusive about perception if the client serializes tools.
- video_control returns one PNG in the final result as a positive control.

## Real-client trial

Install as a separate custom MCP plugin, AgentBridge Video Lab. Use a clean conversation in Plus and then Live with only the experimental plugin. Leave Shared unchanged. Record client, mode, run ID, first/last frame, ACK, final, call count and any user approval delays. Do not show local logs, screenshots or the widget to the model through screen share. Try each prompt with fresh run IDs of 8–48 ASCII letters or digits.

1. Call video_control with run Control01. Read its image and call video_ack with the four-character code in an array.
2. Call video_stream with run Stream05 and fps 5. Read all 10 image codes in order and call video_ack immediately before END if available. Never guess. Report missing frames. Repeat at fps 10 with 20 codes and a new ID.
3. First open video_monitor with run Viewer05 and context false. Then run step 2 with Viewer05. Repeat with context true and a fresh ID. Separately ask what image remains visible on the next turn. Count the monitor as an extra tool call.

## Local controls

Run python test_video.py. Install the sibling frame-lab Node dependencies with npm ci and build its app_host.js using esbuild --bundle --outfile=bridge.js. Set NODE_PATH to that node_modules directory. From an evidence directory with VideoLab running locally use

    node ../../prototypes/video-lab/check.cjs LocalRun5 http://127.0.0.1:18774/mcp 5
    node ../../prototypes/video-lab/check.cjs LocalRun10 http://127.0.0.1:18774/mcp 10
    python ../../prototypes/video-lab/widget_check.py ../frame-lab/bridge.js Chrome03

Use fresh IDs on repetition. The local harness uses a trusted same-origin iframe because Chrome blocked loopback from an opaque sandbox. It checks image load, byte order and host receipt only. It has no ChatGPT model. The DINER local test used --hold 3. Check artifacts/video-lab for logs and PNGs.
