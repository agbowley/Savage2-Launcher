// Offline behaviour of the actual mounted link consumer, with no OS handler,
// game process, network calls, account secrets or GUI.
const { test } = require('node:test'), assert = require('node:assert/strict')
const fs=require('node:fs'),path=require('node:path'),vm=require('node:vm'),ts=require('typescript')
function moduleFor(file, imports, extra={}) {
  const source=fs.readFileSync(path.resolve(__dirname,'..',file),'utf8')
  const code=ts.transpileModule(source,{compilerOptions:{target:ts.ScriptTarget.ES2022,module:ts.ModuleKind.CommonJS,jsx:ts.JsxEmit.ReactJSX}}).outputText
  const ctx={exports:{},require:n=>{if(n in imports)return imports[n];throw Error('Unexpected import: '+n)},Date,Promise,setTimeout,...extra}
  vm.runInNewContext(code,ctx);return ctx.exports
}
const core=moduleFor('src/utils/webJoin.ts',{})
const id='0123456789abcdef0123456789abcdef'
const states={AVAILABLE:0,CHECKING:1,NEW_UPDATE:2,UPDATE_AVAILABLE:3,PLAYING:4}
const defaults={stable:'2.2.5.1',nightly:'2.2.6.29',legacy:'2.1.1.1'}
test('only a unique complete release build can determine the channel',()=>{
 for(const [k,v] of Object.entries(defaults))assert.equal(core.chooseChannel(v,defaults),k)
 for(const v of ['2.2.6','2.2.6.2','2.2.6.290',''])assert.equal(core.chooseChannel(v,defaults),null)
 assert.equal(core.chooseChannel(defaults.stable,{...defaults,nightly:defaults.stable}),null)
 assert.equal(core.chooseChannel(defaults.stable,{...defaults,nightly:null}),null)
})
async function run(opts={}) {
 const errors=[],launch=[],routes=[],posts=[]
 let handler=()=>{},close=()=>{},request=id,effect
 const auth={user:{accountId:'812'},authToken:'fixture',msPassword:'fixture'}
 if(opts.guest)auth.user=null
 const releases=Object.fromEntries(Object.entries(defaults).map(([k,v])=>[k,{latestVersion:v,installedVersion:v,state:states.AVAILABLE,connectToServer:async(a,w)=>launch.push([k,a,w.accountId])}]))
 Object.assign(releases.nightly,opts.nightly||{})
 const app=moduleFor('src/components/WebJoin.tsx',{
  react:{useEffect:cb=>effect=cb,useRef:current=>({current})},
  'react-router-dom':{useNavigate:()=>p=>routes.push(p)},
  '@tauri-apps/api/tauri':{invoke:async n=>{assert.equal(n,'take_web_join');const v=request;request=null;return v}},
  '@tauri-apps/api/event':{listen:async(n,cb)=>{handler=cb;return ()=>{}}},
  '@app/hooks/S2VersionsProvider':{useChannelVersion:c=>releases[c]},
  '@app/hooks/useS2Version':{S2States:states},'@app/stores/AuthStore':{useAuthStore:{getState:()=>auth}},
  '@app/dialogs/dialogUtil':{showErrorDialog:async s=>errors.push(s)},'@app/utils/consts':{repositoryBaseURL:'https://fixture.invalid'},
  '@app/utils/webJoin':core,'@app/utils/webJoinAuth':{authRestored:Promise.resolve()},
  '@app/utils/tauriFetch':{tauriFetchPost:async(url,body,headers)=>{
    assert.equal(url,'https://fixture.invalid/api/server-browser/join/'+id+'/claim');assert.equal(headers.Authorization,'Bearer fixture')
    posts.push(url);if(opts.denied)throw Error('missing')
    if(opts.race)handler()
    if(opts.switchAccount)auth.user={accountId:'813'}
    return {id:'17',address:'9.9.9.9:11235',version:opts.version || defaults.nightly}
  }}
 })
 app.default();close=effect();await new Promise(r=>setTimeout(r,15));close()
 return {launch,errors,routes,posts}
}
test('happy handoff and duplicate signal launch precisely one selected Beta client',async()=>{
 const r=await run({race:true});assert.deepEqual(r.launch,[['nightly','9.9.9.9:11235','812']]);assert.equal(r.posts.length,1);assert.deepEqual(r.errors,[])
})
test('release navigation uses stable or legacy when and only when the wire build matches',async()=>{
 for(const k of ['stable','legacy']){const r=await run({version:defaults[k]});assert.equal(r.launch[0][0],k);assert.deepEqual(r.routes,['/s2/'+k])}
})
test('signed-out, expired, different account, absent, outdated, playing and ambiguous requests cannot launch',async()=>{
 for(const [opt,msg] of [[{guest:true},/Sign in/],[{denied:true},/accounts match/],[{switchAccount:true},/account changed/],
   [{nightly:{installedVersion:null}},/Install or update/],[{nightly:{state:states.UPDATE_AVAILABLE}},/Install or update/],
   [{nightly:{state:states.PLAYING}},/current game/],[{version:'2.2.6.30'},/No single/],[{nightly:{latestVersion:defaults.stable},version:defaults.stable},/No single/]]){
  const r=await run(opt);assert.deepEqual(r.launch,[]);assert.match(r.errors[0],msg)
 }
})


test('Game login and API account IDs must match exactly',()=>{
 assert.equal(core.sameGameAccount('812',812),true)
 for(const [api,ms] of [['812',813],['0812',812],['0',0],['-7',-7],['812',NaN],['1',Infinity]])
  assert.equal(core.sameGameAccount(api,ms),false)
})
test('A beta-labelled server uses only the exact published manifest version',()=>{
 const v='2.2.6.29-beta.2', channels={...defaults,nightly:v}
 assert.equal(core.chooseChannel(v,channels),'nightly')
 assert.equal(core.chooseChannel('2.2.6.29',channels),null)
 assert.equal(core.chooseChannel(v,defaults),null)
 assert.equal(core.chooseChannel(v,{...channels,legacy:v}),null)
})
