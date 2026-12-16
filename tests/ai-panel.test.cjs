const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const js = fs.readFileSync("ui/app.js", "utf8");
const html = fs.readFileSync("ui/index.html", "utf8");

test("AI panel opens, reports mixed results and closes when disabled", () => {
  const elements = {};
  const $ = id => {
    assert.ok(id === "#ai-open" || html.includes('id="' + id.slice(1) + '"'), id);
    return elements[id] ||= {
      style: {setProperty() {}},
      showModal() {this.open = true;},
      close() {this.open = false;},
    };
  };
  const checks = ["ChatGPT","Gemini","Claude","Grok"].map((name,i) =>
    ({name, ok:i<2, detail:"<test>", ms:25}));
  const status = {ai:{state:"partial"}, ai_history:[{at:100, checks, provider:"GeoHide"}]};
  const ctx = vm.createContext({$, status, SERVICES:{}});
  vm.runInContext([
    js.match(/^const esc = .*$/m)[0],
    js.match(/^const AI = .*$/m)[0],
    js.match(/^const AI_STATE = .*$/m)[0],
    js.slice(js.indexOf("function svcState"), js.indexOf("function renderBanners")),
    "renderServices()"
  ].join("\n"),ctx);
  assert.match($("#services").innerHTML, /<button id="ai-open".*?2 из 4.*?<\/button>/s);
  $("#ai-open").onclick();
  assert.ok($("#ai-panel").open);
  assert.equal(($("#ai-results").innerHTML.match(/ai-row/g)||[]).length,4);
  assert.match($("#ai-results").innerHTML,/&lt;test&gt;/);
  assert.match($("#ai-history").innerHTML,/--level:50%/);
  status.ai.state="checking";
  ctx.renderServices();
  assert.ok($("#ai-retry").disabled);
  status.ai=null;
  ctx.renderServices();
  assert.equal($("#ai-panel").open,false);
});

test("DNS comparison requires explicit selection and copies only diagnostic fields", async () => {
  const elements = {};
  const $ = id => elements[id] ||= {scrollIntoView() {}};
  const settings = {ai_provider:"auto"};
  const sample = {id:"webshift", provider:"WebShift", private:"192.168.1.1",
    checks:[{name:"Claude",code:403,detail:"Проверка браузера · HTTP 403",ok:false,ms:240}]};
  let copied;
  const ctx = vm.createContext({$,settings,status:{ai:{state:"partial"}},
    call: async cmd => { assert.equal(cmd,"compare_ai_dns"); return [sample]; },
    saveSetting: async (k,v) => { settings[k]=v; },
    navigator:{clipboard:{writeText: async text => {copied=text;}}}
  });
  vm.runInContext([
    js.match(/^const esc = .*$/m)[0],
    js.slice(js.indexOf("let aiComparison"),js.indexOf("function renderAiPanel")),
    js.slice(js.indexOf("  const feedback ="),js.indexOf('  $("#ai-close").onclick'))
  ].join("\n"),ctx);
  await $("#ai-compare").onclick();
  assert.equal(settings.ai_provider,"auto");
  assert.match($("#ai-matrix").innerHTML,/403/);
  await $("#ai-matrix").onclick({target:{closest:()=>({dataset:{provider:"webshift"}})}});
  assert.equal(settings.ai_provider,"webshift");
  assert.match($("#ai-matrix").innerHTML,/WebShift ✓/);
  await $("#ai-copy").onclick();
  assert.match(copied,/Claude.*403/);
  assert.doesNotMatch(copied,/192\.168/);
  $("#ai-panel").onclose();
  assert.equal($("#ai-matrix").innerHTML,"");
});
