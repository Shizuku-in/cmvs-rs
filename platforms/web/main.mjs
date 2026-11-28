import { AudioDevice } from './audio-device.mjs';
const $ = id => document.getElementById(id);
let canvas = $('canvas'), context, logicalSize = [canvas.width, canvas.height];
let worker, timer, saveKey, audio, audioTimer, commentInput, commentObserver, launch=0;
let outputObserver;
const physical = new Map(), pointers = new Map();
const keyCodes = {Backspace:20,Tab:21,Enter:22,NumpadEnter:22,ShiftLeft:23,ShiftRight:23,ControlLeft:24,ControlRight:24,Escape:25,Space:26,PageUp:27,PageDown:28,End:29,Home:30,Insert:31,Delete:32,ArrowUp:33,ArrowDown:34,ArrowLeft:35,ArrowRight:36,NumpadMultiply:47,NumpadAdd:48,NumpadSubtract:49,NumpadDecimal:50,NumpadDivide:51,Semicolon:112,Equal:113,Comma:114,Minus:115,Period:116,Slash:117,Backquote:118,BracketLeft:119,Backslash:120,BracketRight:121,Quote:122};
for (let i=0;i<10;i++) { keyCodes['Numpad'+i]=37+i; keyCodes['Digit'+i]=76+i; }
for (let i=1;i<=24;i++) keyCodes['F'+i]=51+i;
for (let i=0;i<26;i++) keyCodes['Key'+String.fromCharCode(65+i)]=86+i;
function send(message, transfer = []) { worker?.postMessage(message, transfer); }
function status(text) { $('status').textContent = text; }
function stop(text) {
  launch++;
  closeComment();
  outputObserver?.disconnect(); outputObserver = undefined;
  clearTimeout(timer); clearInterval(audioTimer);
  if(audio) {void audio.close(); audio=undefined;}
  worker?.terminate(); worker = undefined; physical.clear(); pointers.clear();
  $('start').disabled = false; $('stop').disabled = true; $('export').disabled = true;
  if (text) status(text);
}
$('setup').onsubmit = async event => {
  event.preventDefault();
  stop();
  const current=launch;
  const renderer=$('renderer').value;
  $('start').disabled=true; $('stop').disabled=false;
  try {
    const context=new AudioContext({latencyHint:'interactive'});
    audio=new AudioDevice(context);
    await context.resume();
    if(current!==launch) return;
    if(context.state!=='running') throw Error('浏览器未启用音频，请再次点击启动');
  } catch(error) {if(current===launch) stop('音频初始化失败：'+error);return;}
  try {
    if(renderer==='webgpu' && (!navigator.gpu || !canvas.transferControlToOffscreen)) throw Error('此浏览器不支持 WebGPU Worker，请选择 CPU 或使用支持 WebGPU 的浏览器');
    // A transferred canvas cannot be reused, including after stopping or changing backends.
    const replacement=canvas.cloneNode(false);
    canvas.replaceWith(replacement);canvas=replacement;bindCanvas();
    context=renderer==='cpu'?canvas.getContext('2d'):undefined;
    worker = new Worker('./worker.mjs', {type:'module'});
  }
  catch(error) {stop('启动失败：'+error);return;}
  audioTimer=setInterval(()=>send({type:'audio-clock',clock:audio.clock()}),25);
  $('start').disabled = true; $('stop').disabled = false;
  worker.onerror = event => stop('运行失败：' + event.message);
  worker.onmessage = ({data}) => {
    if(data.type==='audio') {
      try {for(const command of data.commands) audio.apply(command);}
      catch(error) {stop('音频输出失败：'+error);}
    }
    else if (data.type === 'status') status(data.text);
    else if (data.type === 'error') stop('运行停止：' + data.text);
    else if (data.type === 'ready') {
      logicalSize=[data.width,data.height];
      if(renderer==='cpu') {canvas.width = data.width; canvas.height = data.height;}
      canvas.classList.toggle('filtered', data.scaleFilter);
      if (data.scaleFilter) {
        canvas.style.setProperty('--canvas-width', `${data.width}px`);
        canvas.style.setProperty('--canvas-ratio', data.width / data.height);
        outputObserver = new ResizeObserver(resizeOutput);
        outputObserver.observe(canvas);
        resizeOutput();
      }
      saveKey = data.saveKey;
      $('export').disabled = false; canvas.focus();
      status(`运行中 · ${renderer==='webgpu'?'WebGPU':'CPU'} · 存档自动保存在当前浏览器`); send({type:'tick'});
    } else if (data.type === 'frame') {
      canvas.style.imageRendering = outputObserver || data.renderMode === 1 ? 'auto' : 'pixelated';
      if (data.pixels) {
        if (canvas.width !== data.width) canvas.width = data.width;
        if (canvas.height !== data.height) canvas.height = data.height;
        context.putImageData(new ImageData(new Uint8ClampedArray(data.pixels.buffer),data.width,data.height),0,0);
      }
    } else if (data.type === 'comment-input') editComment(data.id, data.initial, data.rect, data.maxChars);
    else if (data.type === 'next') timer = setTimeout(() => send({type:'tick'}),data.delay);
    else if (data.type === 'stopped') stop('已停止，存档和设置已保存。');
    else if (data.type === 'quit') stop('游戏已退出，存档已保存。');
    else if (data.type === 'export') {
      const entries = data.entries.map(([path,bytes]) => [path,Array.from(bytes)]);
      const url = URL.createObjectURL(new Blob([JSON.stringify({version:1,saveKey,entries})],{type:'application/json'}));
      const link = document.createElement('a'); link.href=url; link.download='cmvs-saves.json'; link.click();
      setTimeout(() => URL.revokeObjectURL(url),1000); status('存档已导出 · 运行中');
    }
  };
  try {
    const offscreen=renderer==='webgpu'?canvas.transferControlToOffscreen():undefined;
    send({type:'start',canvas:offscreen,files:[...$('game').files].map(file=>({path:file.webkitRelativePath.split('/').slice(1).join('/'),file})),font:$('font').files[0],face:Number($('face').value),profile:$('profile').value.trim(),skip:$('skip').checked,backup:$('backup').files[0],scaleFilter:$('scale-filter').value,renderScale:$('render-scale').value,antiAliasing:$('anti-aliasing').value},offscreen?[offscreen]:[]);
  } catch(error) {stop('启动失败：'+error);}
};
$('stop').onclick = () => {
  if(!worker) {stop('已停止。');return;}
  clearTimeout(timer); $('stop').disabled=true; send({type:'stop'});
};
$('export').onclick = () => send({type:'export'});
$('fullscreen').onclick = () => $('stage').requestFullscreen()
  .then(() => canvas.focus({preventScroll:true}))
  .catch(error => status(String(error)));
function resizeOutput() {
  if (!worker) return;
  const bounds = canvas.getBoundingClientRect();
  send({type:'resize',width:Math.round(bounds.width*devicePixelRatio),height:Math.round(bounds.height*devicePixelRatio)});
}
window.addEventListener('resize', resizeOutput);
document.addEventListener('fullscreenchange', resizeOutput);
document.addEventListener('visibilitychange', () => { if (!document.hidden) resizeOutput(); });
function point(event) {
  const bounds = canvas.getBoundingClientRect();
  return [Math.floor((event.clientX-bounds.left)*logicalSize[0]/bounds.width),Math.floor((event.clientY-bounds.top)*logicalSize[1]/bounds.height)];
}
function closeComment() {
  if (!commentInput) return;
  const input = commentInput;
  commentInput = undefined;
  commentObserver.disconnect();
  input.remove();
}
function editComment(id, initial, [x,y,w,h], maxChars) {
  closeComment();
  const input = document.createElement('input');
  input.id = 'comment-input';
  input.type = 'text';
  input.maxLength = maxChars;
  input.autocomplete = 'off';
  input.setAttribute('aria-label', 'Save comment');
  input.enterKeyHint = 'done';
  input.value = initial;
  commentInput = input;
  const stage = $('stage');
  commentObserver = new ResizeObserver(position);
  commentObserver.observe(canvas);
  commentObserver.observe(stage);
  function position() {
    if (commentInput !== input) return;
    const bounds = canvas.getBoundingClientRect(), container = stage.getBoundingClientRect();
    const sx = bounds.width/logicalSize[0], sy = bounds.height/logicalSize[1];
    const width = Math.min(bounds.width, Math.max(120, w*sx)), height = Math.max(28, h*sy);
    Object.assign(input.style, {
      left:`${bounds.left-container.left-stage.clientLeft+(x+w/2)*sx-width/2}px`,
      top:`${bounds.top-container.top-stage.clientTop+(y+h/2)*sy-height/2}px`,
      width:`${width}px`, height:`${height}px`, fontSize:`${Math.max(16, 20*sy)}px`,
    });
  }
  function finish(accept) {
    if (commentInput !== input) return;
    send({type:'comment-input',id,text:accept?input.value:null});
    closeComment();
    canvas.focus({preventScroll:true});
  }
  input.onkeydown = event => {
    if (event.isComposing || event.keyCode === 229) return;
    if (event.key === 'Enter' || event.key === 'Escape') {
      event.preventDefault();
      if (!event.repeat) finish(event.key === 'Enter');
    }
  };
  input.onblur = () => { if (document.hasFocus()) finish(true); };
  stage.append(input);
  position();
  input.focus({preventScroll:true});
  input.select();
}
function bindCanvas() {
  canvas.oncontextmenu = event => event.preventDefault();
  // DOM buttons is a bit mask in left, right, middle, back, forward order.
  const buttons = [1, 3, 2, 6, 7];
  function heldButtons() {
    let mask = 0;
    for (const value of pointers.values()) mask |= value;
    return mask;
  }
  function updatePointer(event, mask, cancel = false) {
    const before = heldButtons();
    if (mask) pointers.set(event.pointerId, mask);
    else pointers.delete(event.pointerId);
    const after = heldButtons();
    if (!cancel) send({type:'input',pointer:point(event)});
    buttons.forEach((key, index) => {
      const bit = 1 << index;
      if ((before ^ after) & bit) {
        const down = Boolean(after & bit);
        send({type:'input',key,down,pulse:down ? key : undefined,cancel:cancel ? key : undefined});
      }
    });
  }
  canvas.onpointermove = event => updatePointer(event, pointers.has(event.pointerId) ? event.buttons : 0);
  canvas.onpointerdown = event => {
    event.preventDefault(); void audio?.context.resume(); canvas.focus(); canvas.setPointerCapture(event.pointerId);
    updatePointer(event, event.buttons);
  };
  canvas.onpointerup = event => updatePointer(event, event.buttons);
  canvas.onpointercancel = event => updatePointer(event, 0, true);
  canvas.addEventListener('wheel',event => {event.preventDefault(); send({type:'input',pulse:event.deltaY<0?4:5});},{passive:false});
  canvas.onkeydown = event => {
    const key = keyCodes[event.code]; if (!key) return;
    event.preventDefault();
    if (event.repeat || physical.has(event.code)) return;
    physical.set(event.code,key);
    send({type:'input',key,down:true,pulse:key});
  };
  canvas.onblur = () => {
    if (commentInput) {
      const mouse = buttons.filter((_, i) => heldButtons() & (1 << i));
      for (const key of mouse) send({type:'input',key,down:false,cancel:key});
      for (const key of new Set(physical.values())) send({type:'input',key,down:false});
    } else send({type:'input',focused:false});
    pointers.clear(); physical.clear();
  };
  canvas.onfocus = () => send({type:'input',focused:true});
}
bindCanvas();
window.addEventListener('keyup',event => {
  const key = physical.get(event.code); physical.delete(event.code);
  if (key && ![...physical.values()].includes(key)) send({type:'input',key,down:false});
});
window.addEventListener('blur',() => {physical.clear();pointers.clear();send({type:'input',focused:false});});
window.addEventListener('focus',() => send({type:'input',focused:document.activeElement===canvas || Boolean(commentInput)}));
