// Offline fixture driver. Replace only the model turn with a fixed proposal;
// the registered create_commit implementation still calls the real Pi UI.
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import register from './src/commit.ts';

const linked = "__LINKED_FIXTURE__";
const message = 'test: commit linked fixture hunk';

export default function fixture(pi: any) {
    pi.on('session_start', (_event: unknown, ctx: any) => {
        if (ctx.cwd === "__PRIMARY_FIXTURE__") {
            writeFileSync(join(ctx.cwd, '.fixture-primary-ready'), 'Pi session ready\n', {flag: 'wx'});
        }
    });
    let tool: any;
    let prompt: string | undefined;
    let used = false;
    register(new Proxy(pi, { get(target, key) {
        if (key === 'registerTool') return (definition: any) => {
            if (definition.name === 'create_commit') tool = definition;
            return target.registerTool(definition);
        };
        if (key === 'sendMessage') return (request: any, options: any) => {
            if (request.customType !== 'pithos-commit-workflow' || !options?.triggerTurn || !request.content)
                throw new Error('Unexpected fixture workflow request');
            prompt = request.content;
        };
        if (key === 'registerCommand') return (name: string, command: any) => target.registerCommand(name, {
            ...command,
            async handler(args: string, ctx: any) {
                if (args.trim() || used || ctx.cwd !== linked) {
                    ctx.ui.notify('Fixture: use /commit once, with no arguments, in the linked session.', 'warning');
                    return;
                }
                prompt = undefined;
                await command.handler(args, ctx);
                if (!prompt) return;
                used = true;
                const result = await tool.execute('disposable-fixture', {message}, ctx.signal, undefined, ctx);
                const {committed, reason, hash} = result.details;
                writeFileSync(join(linked, '.fixture-result.json'), JSON.stringify({committed, reason: reason ?? null, commit: hash ?? null}));
                ctx.ui.notify(result.content[0].text, committed ? 'info' : 'warning');
            },
        });
        return Reflect.get(target, key);
    }}));
}
