import {test,expect,type Page} from '@playwright/test';
import { UI_BASE, stubHost, type HostStub, type Workspace } from './host-control';

// Drives the real onboarding surface through a stateful configuration backend behind the host API.
async function openSetup(page:Page, initial:{profile?:string|null;modelReady?:boolean;recent?:Workspace[];warm?:()=>unknown;holdModels?:boolean;providers?:(generation:number)=>unknown[]|null|undefined}={}):Promise<HostStub> {
 await page.addInitScript(()=>{
  localStorage.setItem('jouzu.ui.language','en');
  (window as any).isTauri=true;
  (window as any).__TAURI_EVENT_PLUGIN_INTERNALS__={unregisterListener:()=>{}};
  (window as any).__TAURI_INTERNALS__={
   metadata:{currentWindow:{label:'main'},currentWebview:{label:'main'}},
   transformCallback:()=>1, unregisterCallback:()=>{},
   invoke:async (command:string)=>{
    if(command==='component_versions')return {jouzu:'0.1.18',development:true};
    if(command.includes('version'))return '0.1.0';
    return 1;
   }
  };
 });
 const s={profile:initial.profile ?? null,modelReady:initial.modelReady ?? false,signedIn:initial.modelReady ?? false};
 const snapshot=()=>({schemaVersion:1,modelReady:s.modelReady,profile:s.profile,account:{signedIn:s.signedIn},customProviders:[],models:[]});
 // A device sign-in shows its code and blocks until it settles or is cancelled, like the real backend.
 const deviceSignIn=(host:HostStub, device:Record<string,unknown>, done:()=>void)=>new Promise((resolve,reject)=>{
  host.device(device);
  const timer=setTimeout(()=>{stop();done();resolve(snapshot());},8000);
  const stop=host.onCancel(()=>{clearTimeout(timer);stop();reject(new Error('cancelled'));});
 });
 let stub:HostStub|undefined;
 await stubHost(page,{workspaces:initial.recent,warm:initial.warm,holdModels:initial.holdModels,providers:initial.providers,control:(body,host)=>{
  stub=host;
  const action=body?.action;
  if(action==='profile')s.profile=String(body.profile);
  if(action==='shisa-logout'){s.signedIn=false;s.modelReady=false;}
  if(action==='custom-provider')s.modelReady=true;
  if(action==='shisa-login')return deviceSignIn(host,{url:'https://platform.shisa.ai/connect',code:'DEMO-1234'},()=>{s.signedIn=true;});
  if(action==='provider-oauth')return deviceSignIn(host,{provider:'openai-codex',url:'https://auth.openai.com/codex/device',code:'DEMO-CODE'},()=>{});
  return snapshot();
 }});
 await page.goto(UI_BASE);
 await expect.poll(()=>stub!==undefined).toBe(true);
 return stub!;
}

test('a missing model with languages already saved opens the connect-a-model page directly', async ({page}) => {
 await openSetup(page,{modelReady:false});
 await expect(page.getByRole('heading',{name:'Connect a model'})).toBeVisible();
 await expect(page.getByRole('button',{name:'Sign in to Shisa',exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:'English',exact:true})).toHaveCount(0);
});

test('Shisa authorization keeps its actions together and cancels cleanly', async ({page}) => {
 await openSetup(page,{modelReady:false});
 await page.getByRole('button',{name:'Sign in to Shisa',exact:true}).click();
 const open=page.getByRole('button',{name:'Open in browser',exact:true});
 const cancel=page.getByRole('button',{name:'Cancel',exact:true});
 await expect(open).toBeVisible();
 const a=await open.boundingBox(), b=await cancel.boundingBox();
 expect(a?.y).toBe(b?.y);
 expect(b!.x+b!.width).toBeLessThan(a!.x);
 await cancel.click();
 await expect(open).toHaveCount(0);
 await expect(page.getByRole('button',{name:'Sign in to Shisa',exact:true})).toBeVisible();
});

test('Codex OAuth is an Add Provider entry, under the runtime\'s name, and cancels cleanly', async ({page}) => {
 await openSetup(page,{modelReady:false});
 await page.getByRole('combobox',{name:'Service',exact:true}).click();
 await page.getByRole('option',{name:'OpenAI Codex (legacy)',exact:true}).click();
 await expect(page.getByText('OpenAI (ChatGPT Plus/Pro)',{exact:true})).toBeVisible();
 await page.getByRole('button',{name:'Sign in',exact:true}).click();
 await expect(page.getByLabel('Sign-in URL',{exact:true})).toHaveValue('https://auth.openai.com/codex/device');
 await expect(page.getByLabel('Device code',{exact:true})).toHaveValue('DEMO-CODE');
 await page.getByRole('button',{name:'Cancel',exact:true}).click();
 await expect(page.getByRole('button',{name:'Sign in',exact:true})).toBeVisible();
});

// #286: sign-in is offered wherever the runtime lists it, not for one provider id.
test('OpenAI offers its ChatGPT sign-in and a key, as the runtime lists them', async ({page}) => {
 await openSetup(page,{modelReady:false});
 await page.getByRole('combobox',{name:'Service',exact:true}).click();
 await page.getByRole('option',{name:'OpenAI',exact:true}).click();
 await expect(page.getByText('OpenAI (ChatGPT subscription)',{exact:true})).toBeVisible();
 await expect(page.getByRole('button',{name:'Sign in',exact:true})).toBeVisible();
 await expect(page.getByLabel('API key',{exact:true})).toBeVisible();
});

test('a configured model opens the workspace', async ({page}) => {
 await openSetup(page,{modelReady:true,recent:[{id:'w1',path:'C:/Projects/Jouzu',environment:{kind:'windows'}}]});
 await expect(page.getByRole('button',{name:'New session',exact:true})).toBeVisible();
 await expect(page.getByRole('heading',{name:'Connect a model'})).toHaveCount(0);
});

// #269: while the folder's runtime starts, the start-up screen says which step
// the host reports the start is at, and when the host gives up on it, not only
// the seconds it has taken.
test('the start-up screen shows the step the runtime start is at', async ({page}) => {
 const steps=['prepare','process','loading'];
 let step=0;
 let release=false;
 await openSetup(page,{modelReady:true,recent:[{id:'w1',path:'C:/Projects/Jouzu',environment:{kind:'windows'}}],
  warm:()=>release?{state:'ready',workspace:'C:/Projects/Jouzu'}:{state:'starting',step:steps[step],limitMs:300000,elapsedMs:1000}});
 const line=page.getByTestId('warm-step');
 await expect(page.getByRole('heading',{name:/Starting the Jouzu runtime for this folder/})).toBeVisible();
 await expect(line).toHaveText("Preparing Jouzu's settings · gives up after 300 s and says why");
 step=1;
 await expect(line).toHaveText('Starting the runtime process · gives up after 300 s and says why');
 step=2;
 await expect(line).toHaveText('Loading Node and extensions · gives up after 300 s and says why');
 release=true;
 await expect(page.getByRole('button',{name:'New session',exact:true})).toBeVisible();
 await expect(line).toHaveCount(0);
});

test('#276: until the runtime has answered which models exist, no chat is shown', async ({page}) => {
 const host=await openSetup(page,{modelReady:false,holdModels:true});
 // A runtime installed on a first run, still to answer: nothing tells a new user from one with a model.
 const waiting=page.getByRole('region',{name:'Connecting to Jouzu…',exact:true});
 await expect(waiting).toBeVisible();
 await page.waitForTimeout(1500);
 await expect(waiting).toBeVisible();
 await expect(page.getByRole('heading',{name:'Connect a model'})).toHaveCount(0);
 const covered=await page.getByRole('button',{name:'New session',exact:true}).click({trial:true,timeout:1000}).then(()=>false,()=>true);
 expect(covered).toBe(true);
 // It answers: no model at all, so the setup page opens.
 host.answerModels();
 await expect(page.getByRole('heading',{name:'Connect a model'})).toBeVisible();
 await expect(waiting).toHaveCount(0);
});

// The setup page never waits for the provider report: Shisa sign-in works at once,
// and only the provider picker, which needs the runtime's list, says it is loading.
test('before the runtime reports its providers, Shisa sign-in works and only the picker is loading', async ({page}) => {
 await openSetup(page,{modelReady:false,providers:()=>undefined});
 await expect(page.getByRole('heading',{name:'Connect a model'})).toBeVisible();
 await expect(page.getByText('Sign in with Shisa or connect another provider to get started.')).toBeVisible();
 await expect(page.getByRole('button',{name:'Sign in to Shisa',exact:true})).toBeEnabled();
 await expect(page.locator('[data-providers-state]')).toHaveCount(0);
 await page.getByRole('combobox',{name:'Service'}).click();
 await expect(page.getByRole('status').filter({hasText:'Loading providers'})).toBeVisible();
});

test('a runtime that reported no providers: the picker says so and offers Check again', async ({page}) => {
 let reported=false;
 await openSetup(page,{modelReady:false,providers:()=>reported?undefined:null});
 await expect(page.getByRole('button',{name:'Sign in to Shisa',exact:true})).toBeEnabled();
 await page.getByRole('combobox',{name:'Service'}).click();
 const unavailable=page.locator('[data-providers-state="unavailable"]');
 await expect(unavailable).toContainText('Providers could not be listed.');
 reported=true;
 await unavailable.getByRole('button',{name:'Check again'}).click();
 await expect(page.locator('[data-providers-state="checking"]')).toBeVisible();
});
