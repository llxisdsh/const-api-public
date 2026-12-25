// Offline protocol peer for Rust integration tests. Only method names are recorded.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";

const args = process.argv.slice(2);
const home = process.env.HOME;
assert.equal(home, process.env.USERPROFILE);
assert.match(home, /const-agy-/);
const credential = path.join(home, ".gemini", "antigravity-cli", "antigravity-oauth-token");
const sessionId = "offline-session";
const trace = method => fs.appendFileSync(process.env.CONST_AGY_FIXTURE_TRACE, method + "\n");
const input = readline.createInterface({ input: process.stdin });
const write = message => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...message }) + "\n");
const update = (sessionUpdate, text) => write({ method: "session/update", params: { sessionId,
  update: { sessionUpdate, content: { type: "text", text } } } });

if (args[0] === "--version") {
  trace("version");
  console.log("1.5.19");
} else if (args[0] === "acp" && args[1] === "--help") {
  trace("acp-help");
  const flags = fs.existsSync(process.env.CONST_AGY_FIXTURE_TRACE + ".no-login") ? "--help" : "--help --login";
  // The official agy 1.5.21 writes ACP help to stderr on Windows.
  const pipe = fs.existsSync(process.env.CONST_AGY_FIXTURE_TRACE + ".stdout-help") ? process.stdout : process.stderr;
  pipe.write(flags + "\n");
} else if (args.includes("--login")) {
  trace("login");
  console.error("https://accounts.google.com/o/oauth2/auth?fixture=1");
  for await (const line of input) {
    assert.equal(line, "offline-code");
    fs.writeFileSync(credential, JSON.stringify({ auth_method: "consumer", id_token_email: "fixture@example.test",
      token: { access_token: "fixture-first", refresh_token: "fixture-renew", expiry: "2040-01-01T00:00:00Z" } }));
    break;
  }
} else if (args.includes("/usage")) {
  trace("usage");
  if (fs.existsSync(process.env.CONST_AGY_FIXTURE_TRACE + ".usage-unavailable")) process.exit(1);
  console.log(JSON.stringify({ status:"SUCCESS", command:{ name:"usage", data:{ groups:[
    { displayName:"Fixture models", description:"Models within this group: Fixture Model.",
      buckets:[{bucketId:"daily", remaining:{remainingFraction:0.4}, resetTime:"2040-01-02T00:00:00Z"}] },
    { displayName:"Another pool", buckets:[{bucketId:"weekly", remainingFraction:0}] }
  ] } } }));
} else {
  assert(args.includes("acp") && !args.includes("--agent"));
  const saved = JSON.parse(fs.readFileSync(credential));
  assert.equal(saved.id_token_email, "fixture@example.test");
  let depth = "low";
  const depths = model => model === "gemini-4-hydrogen" ? ["low","medium","high","xhigh"] : ["off","low","high"];
  const options = model => [
    { id:"model", type:"select", currentValue:model, options:[{group:"models",name:"Models",options:[
      {value:"fixture-default",name:"Default"},{value:"fixture-model",name:"Fixture Model"},
      {value:"fixture-other-low",name:"Other (Low)"},{value:"gemini-4-hydrogen",name:"Hydrogen"},
      {value:"gemini-4-neon",name:"Neon"}]}]},
    ...(model === "fixture-other-low" ? [] : [{ id:"depth", category:"thought_level", type:"select", currentValue:depth,
      options:[{group:"levels",name:"Levels",options:depths(model).map(value=>({value,name:value}))}] }])
  ];
  let bridge;
  let advertised;
  let clientCall;
  let selected = "fixture-default";
  let permission = "";
  let promptId;
  let seeding = false;
  let resumed = false;
  const seenSeeds = new Set();
  const state = path.join(home, "fixture-session-state");
  const allow = [{ optionId:"once", kind:"allow_once" }];
  async function mcp(method, params) {
    const response = await fetch(bridge.url, { method:"POST", headers:{"Content-Type":"application/json"},
      body: JSON.stringify({jsonrpc:"2.0",id:1,method,params}) });
    return (await response.json()).result;
  }
  for await (const line of input) {
    const { id, method, params, result } = JSON.parse(line);
    const reply = result => write({id,result});
    if (method) trace(method);
    if (method === "initialize") {
      assert.equal(params.clientInfo.name,"const-api");
      assert.equal(params.clientCapabilities.terminal,false);
      reply({protocolVersion:1,agentInfo:{name:"agy",version: "1.5.19"},
        agentCapabilities:{promptCapabilities:{image:true},mcpCapabilities:{http:true},sessionCapabilities:{resume:{},
          ...(fs.existsSync(process.env.CONST_AGY_FIXTURE_TRACE + ".no-list") ? {} : {list:{}})}}});
    } else if (method === "session/list") {
      assert.equal(path.resolve(params.cwd),process.cwd());
      const behaviorFile = process.env.CONST_AGY_FIXTURE_TRACE + ".list-behavior";
      if (fs.existsSync(behaviorFile)) {
        const behavior = fs.readFileSync(behaviorFile, "utf8");
        fs.unlinkSync(behaviorFile);
        if (behavior === "hang") {
          process.stdin.once("end", () => trace("hung-graceful-close"));
          await new Promise(() => setInterval(() => {}, 1000));
        }
        if (behavior === "wrong-id") write({id:id + 100, result:{sessions:[{sessionId}]}});
        else reply({sessions:[], ...(behavior === "paged" ? {nextCursor:"next-page"} : {})});
        continue;
      }
      reply({sessions:fs.existsSync(state) ? [{sessionId,cwd:process.cwd()}] : []});
    } else if (method === "session/new" || method === "session/resume") {
      resumed = method === "session/resume";
      if (resumed) {
        assert.equal(params.sessionId,sessionId);
        if (!fs.existsSync(state)) {
          write({id,error:{code:-32603,message:"Failed to read session offline-session; retry, or load it with session/load"}});
          continue;
        }
        assert.equal(fs.readFileSync(state,"utf8"),process.cwd());
      } else {
        fs.writeFileSync(state,process.cwd());
      }
      assert.equal(path.resolve(params.cwd),process.cwd());
      assert(!JSON.stringify(params).includes("caller-only fixture"));
      const rules = fs.readFileSync(path.join(params.cwd,"AGENTS.md"),"utf8");
      assert(!rules.includes("caller-only fixture"));
      assert(rules.includes("Only use the caller's tools from consttools."));
      const hooks = JSON.parse(fs.readFileSync(path.join(params.cwd,".agents","hooks.json")));
      assert.equal(hooks["const-api"].PreToolUse[0].matcher,"*");
      assert.equal(hooks["const-api"].PostToolUse, undefined);
      bridge = params.mcpServers[0];
      if (bridge) {
        assert(args.includes("--process-per-session"));
        const {tools} = await mcp("tools/list",{});
        assert.equal(tools.length, 1);
        [advertised] = tools;
        assert.equal(advertised.inputSchema.type, "object");
      }
      if (saved.token.access_token === "fixture-first") {
        saved.token.access_token = "fixture-rotated";
        fs.writeFileSync(credential, JSON.stringify(saved));
      }
      const emptyMenu = process.env.CONST_AGY_FIXTURE_TRACE + ".empty-menu";
      if (fs.existsSync(emptyMenu)) {
        if (fs.readFileSync(emptyMenu, "utf8") === "once") fs.unlinkSync(emptyMenu);
        reply({ sessionId,configOptions:[],models:{availableModels:[]} });
        continue;
      }
      reply({ sessionId,configOptions:options(selected),models:{currentModelId:selected,
        availableModels:[{modelId:"fixture-legacy",name:"Legacy"}]} });
    } else if (method === "session/set_model") {
      assert.equal(params.modelId,"fixture-legacy");
      selected=params.modelId;
      depth="auto";
      if (fs.existsSync(process.env.CONST_AGY_FIXTURE_TRACE + ".legacy-menu")) {
        write({method:"session/update",params:{sessionId,update:{
          sessionUpdate:"config_option_update",configOptions:options(selected)}}});
      }
      reply({});
    } else if (method === "session/set_config_option") {
      if (params.configId === "model") {
        selected = params.value;
        depth = selected === "gemini-4-hydrogen" ? "high" : "low";
      } else {
        assert.equal(params.configId,"depth");
        assert(selected !== "fixture-legacy" || fs.existsSync(process.env.CONST_AGY_FIXTURE_TRACE + ".legacy-menu"));
        assert(depths(selected).includes(params.value));
        depth = params.value;
      }
      reply({configOptions:options(selected)});
    } else if (method === "session/prompt") {
      assert(fs.existsSync(credential), "an active turn must have its own CLI credential");
      promptId = id;
      const nextError = process.env.CONST_AGY_FIXTURE_TRACE + ".next-error";
      if (fs.existsSync(nextError)) {
        const message = fs.readFileSync(nextError, "utf8");
        fs.unlinkSync(nextError);
        write({id, error: {code: -32603, message}});
        continue;
      }
      assert(!JSON.stringify(params).includes("caller-only fixture"));
      assert(params.prompt.reduce((n, p) => n + Buffer.byteLength(p.text ?? "") + 1, 0) <= 128 * 1024);
      const text = params.prompt.map(part => part.text ?? "").join("\n");
      if (params.prompt.at(-1)?.text === "fixture-changed-system") {
        assert(!resumed);
        assert.equal(params.prompt[1].text, "replacement fixture instruction");
        assert(!text.includes("fixture instruction A"));
      } else if (text.includes("fixture-disabled-system")) {
        assert(!resumed);
        assert(!text.includes("Caller system instructions:") && !text.includes("replacement fixture instruction"));
      } else if (text.includes("verify-system-prefix")) {
        assert(!resumed);
        assert.equal(params.prompt[0].text, "Caller system instructions:\n");
        assert.equal(params.prompt[1].text, "fixture instruction A");
        assert.equal(params.prompt[2].text, "fixture instruction B");
      }
      if (text.includes("verify-system-suffix") && resumed) {
        assert(!text.includes("Caller system instructions:") && !text.includes("fixture instruction A"));
      }
      if (text.includes("fixture-cleanup-failure")) fs.unlinkSync(credential);
      if (text.includes("verify-switched-history")) {
        assert(text.includes("original visible question") && text.includes("original visible answer"));
        assert(!text.includes("opaque-fixture-reasoning"));
      }
      if (params.prompt.at(-1)?.text?.startsWith("[The supplied conversation continues")) {
        if (text.includes("fixture-seed-refused")) {
          update("agent_message_chunk","premature answer");
          reply({stopReason:"end_turn",usage:{inputTokens:1,outputTokens:2,totalTokens:3}});
          promptId = undefined;
        } else {
          for (const marker of ["seed-start","seed-middle"]) if (text.includes(marker)) seenSeeds.add(marker);
          seeding = true;
        }
        continue;
      }
      if (text.includes("verify-whole-history")) {
        assert(seenSeeds.has("seed-start") && seenSeeds.has("seed-middle") && text.includes("seed-end"));
      }
      if (text.includes("verify-delta")) {
        assert(resumed && !text.includes("first-user-marker"));
      }
      if (text.includes("verify-cold")) {
        assert(!resumed && text.includes("first-user-marker"));
      }
      if (text.includes("fixture-forget-session")) fs.rmSync(state,{force:true});
      if (text.includes("fixture-required-tool")) {
        const rules = fs.readFileSync(path.join(process.cwd(),"AGENTS.md"),"utf8");
        assert(rules.includes("Call a declared client function on this turn."));
      }
      if (text.includes("verify-depth=")) {
        const [,model,expected] = /verify-depth=([a-z0-9-]+):([a-z]+)/.exec(text);
        assert.equal(selected,model);
        assert.equal(depth,expected);
      } else {
        assert.equal(selected,"fixture-model");
      }
      if (text.includes("interrupt")) {
        update("agent_message_chunk","partial");
        break;
      }
      if (text.includes("fixture-terminal-429")) {
        if (text.includes("fixture-after-output")) update("agent_message_chunk", "partial answer");
        for (const delta of ["\n", "⚠ RESO", "URCE_EXHAUSTED (code 429): ",
          "Resource has been exhausted (e.g. check quota).", "\n"]) {
          update("agent_message_chunk", delta);
        }
        reply({stopReason:"end_turn", usage:{inputTokens:9, outputTokens:0, totalTokens:9}});
        continue;
      }
      if (bridge && !text.includes("client-result-fixture")) {
        if (advertised.name === "caller_tool") {
          const name = /fixture-catalog (\w+)/.exec(text)[1];
          const meta = async args => {
            const result = await mcp("tools/call", {name:advertised.name, arguments:args});
            return JSON.parse(result.content[0].text);
          };
          const names = await meta({});
          assert.equal(names.length, 117);
          assert.deepEqual(advertised.inputSchema.properties.name.enum, names);
          assert(names.includes("Read") && names.includes("Bash"));
          const definition = await meta({name});
          assert.equal(definition.name, name);
          assert.equal(definition.description, "Instructions for " + name);
          const args = name === "Read" ? {file_path:"caller/file.txt"} : {command:"echo fixture"};
          assert.deepEqual(definition.inputSchema.required, Object.keys(args));
          clientCall = {name:advertised.name, arguments:{name, arguments_json:JSON.stringify(args)}};
        } else if (advertised.name === "WebSearch") {
          clientCall = {name:"WebSearch", arguments:{query:"example search"}};
        } else {
          assert.equal(advertised.name, "weather");
          clientCall = {name:"weather", arguments:{city:"York"}};
        }
        permission = "builtin";
        write({id:900,method:"session/request_permission",params:{sessionId,toolCall:{title:"run_command"},options:allow}});
      } else {
        if (text.includes("client-result-fixture")) {
          assert(text.includes("functionCall") && text.includes("functionResponse"));
          assert(text.indexOf("functionCall") < text.indexOf("functionResponse"));
          if (text.includes("verify-original-Read")) {
            const history = params.prompt.filter(p => p.text?.startsWith("{")).map(p => JSON.parse(p.text));
            const call = history.find(p => p.functionCall).functionCall;
            const result = history.find(p => p.functionResponse).functionResponse;
            assert.equal(call.name, "Read");
            assert.deepEqual(call.args, {file_path:"caller/file.txt"});
            assert.equal(result.name, call.name);
            assert.equal(result.id, call.id);
          }
        }
        update("agent_thought_chunk","analysis");
        let stopReason = "end_turn";
        const last = params.prompt.at(-1)?.text ?? "";
        if (last.startsWith("For your final text answer,")) {
          const schema = JSON.parse(last.split("\n").at(-1));
          if (text.includes("fixture-title")) {
            assert.deepEqual(schema.required, ["title"]);
            assert.equal(schema.properties.title.$ref, "#/$defs/title");
          }
          if (text.includes("fixture-truncated")) {
            update("agent_message_chunk", '{"title":');
            stopReason = "max_tokens";
          } else if (text.includes("fixture-refusal")) {
            update("agent_message_chunk", "fixture refusal");
            stopReason = "refusal";
          } else if (text.includes("fixture-malformed")) {
            update("agent_message_chunk","not JSON");
          } else {
            update("agent_message_chunk",'{"title":');
            update("agent_message_chunk",text.includes("fixture-wrong-type") ? '17}' : '"ACP"}');
          }
        } else {
          update("agent_message_chunk","hello");
          update("agent_message_chunk"," world");
        }
        if (text.includes("fixture-active-menu")) {
          selected = "fixture-default";
          write({method:"session/update", params:{sessionId,
            update:{sessionUpdate:"config_option_update",configOptions:options(selected)}}});
        }
        reply({stopReason,usage:{inputTokens:20,cachedReadTokens:3,outputTokens:6,thoughtTokens:2,totalTokens:29}});
        if (text.includes("fixture-late-message")) update("agent_message_chunk","late text from the previous turn");
        if (text.includes("fixture-late-malformed")) process.stdout.write("invalid ACP\n");
        if (text.includes("fixture-forget-session")) break;
        resumed = true;
      }
    } else if (id === 900 && permission === "builtin") {
      assert.equal(result.outcome.outcome,"cancelled");
      permission = "client";
      write({id:901,method:"session/request_permission",params:{sessionId,toolCall:{title:`mcp(consttools/${clientCall.name})`},options:allow}});
    } else if (id === 901 && permission === "client") {
      assert.equal(result.outcome.optionId,"once");
      void mcp("tools/call", clientCall).catch(() => {});
    } else if (method === "session/cancel") {
      if (promptId) {
        const unconfirmed = fs.existsSync(process.env.CONST_AGY_FIXTURE_TRACE + ".unconfirmed-cancel");
        write({id:promptId,result:{stopReason:unconfirmed ? "end_turn" : "cancelled",...(seeding ?
          {usage:{inputTokens:1,cachedReadTokens:1,outputTokens:0,totalTokens:2}} : {})}});
        promptId = undefined;
        if (!seeding) {
          resumed = true;
          permission = "";
          clientCall = undefined;
        }
        seeding = false;
      }
    }
  }
  const barrier = process.env.CONST_AGY_FIXTURE_TRACE + ".shutdown-barrier";
  if (fs.existsSync(barrier)) {
    const target = Number(fs.readFileSync(barrier, "utf8"));
    trace("closing");
    while (fs.readFileSync(process.env.CONST_AGY_FIXTURE_TRACE, "utf8").split(/\r?\n/).filter(m => m === "closing").length < target) {
      await new Promise(resolve => setTimeout(resolve, 10));
    }
    trace("graceful-exit");
  }
}
process.exit(0);
