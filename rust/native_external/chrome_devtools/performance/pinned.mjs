import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const [processor, frame] = process.argv.slice(1);
const moduleUrl = pathToFileURL(processor);
const { overrideDevToolsGlobals } = await import(new URL('../devtools/DevtoolsUtils.js', moduleUrl));
// Analyze evidence already in the trace. Never fetch page URLs or external source maps.
overrideDevToolsGlobals({ loadResource: async () => { throw new Error('External resources are unavailable for local trace analysis'); } });
const { parseRawTraceBuffer, getInsightOutput } = await import(moduleUrl);
const parsed = await parseRawTraceBuffer(readFileSync(0));
if (parsed.error)
    throw new Error(parsed.error);

const names = [
    'Cache', 'DOMSize', 'DuplicatedJavaScript', 'FontDisplay', 'ForcedReflow',
    'ImageDelivery', 'LegacyJavaScript', 'ModernHTTP', 'NetworkDependencyTree',
    'SlowCSSSelector', 'ThirdParties', 'RenderBlocking',
];
const sets = [];
for (const set of parsed.insights?.values() ?? []) {
    const navigation = set.navigation;
    const targetFrame = navigation?.args?.frame ?? navigation?.args?.data?.frame ?? set.frameId;
    if (targetFrame !== frame)
        continue;
    const insights = {};
    for (const name of names) {
        try {
            const { output } = getInsightOutput(parsed, set.id, name);
            if (typeof output === 'string' && output.length)
                insights[name] = output;
        } catch {
            // Other insights can still have evidence when this formatter fails.
        }
    }
    sets.push({ start: navigation?.ts ?? null, insights });
}
process.stdout.write(JSON.stringify(sets));
