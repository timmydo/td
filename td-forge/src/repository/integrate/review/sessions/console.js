"use strict";
const find = selector => document.querySelector(selector);
const title = find("#title"), statusLine = find("#status"), screenBox = find("#screen");
const input = find("#input"), detach = find("#detach"), tools = find("#tools");
const canvas = find("canvas"), ctx = canvas.getContext("2d", {alpha:false});
const cursor = document.createElement("div");
cursor.style.cssText = "position:absolute;pointer-events:none;background:#c0ffe678";
screenBox.append(cursor);
const cw = 9, ch = 19, ink = "#e0edeb", paper = "#0e191c";
let rows, cols, row, col, visible, appKeys, bracketed, attr, escape;
function fit() {
    const w = Math.min(400, Math.max(1, Math.floor(screenBox.clientWidth / cw)));
    const h = Math.min(160, Math.max(1, Math.floor(screenBox.clientHeight / ch)));
    if (w === cols && h === rows) return false;
    cols = w;
    rows = h;
    const scale = Math.min(2, window.devicePixelRatio || 1);
    const font = ctx.font;
    canvas.width = Math.ceil(w * cw * scale);
    canvas.height = Math.ceil(h * ch * scale);
    canvas.style.width = w * cw + "px";
    canvas.style.height = h * ch + "px";
    ctx.scale(scale, scale);
    ctx.font = font;
    clear();
    return true;
}
function clear() {
    ctx.fillStyle = paper;
    ctx.fillRect(0, 0, cols * cw, rows * ch);
    cursor.hidden = true;
}
const palette = ["#18272b","#e26969","#6abb81","#d8bc64","#6c9ddc","#b98bce","#5bbdb7","#c9d5d6",
    "#758589","#ff918c","#94df9f","#ffdd83","#92bffd","#dfa5f6","#84e2db","#ffffff"];
function indexed(n) {
    if (n < 16) return palette[n];
    if (n >= 232) {
        const v = 8 + (n - 232) * 10;
        return "rgb(" + [v,v,v] + ")";
    }
    n -= 16;
    return "rgb(" + [36,6,1].map(step => [0,95,135,175,215,255][Math.floor(n/step)%6]) + ")";
}
// td-mux always begins a style with reset and paints from absolute positions.
function style(args) {
    attr = {fg:ink, bg:paper};
    while (args.length) {
        const code = args.shift();
        if (code === 1) attr.bold = true;
        if (code === 2) attr.faint = true;
        if (code === 3) attr.italic = true;
        if (code === 4) attr.line = true;
        if (code === 7) attr.reverse = true;
        if (code === 9) attr.strike = true;
        if (code === 38 || code === 48 || code === 58) {
            const mode = args.shift();
            const rgb = args.splice(0, mode === 2 ? 3 : 1);
            if (rgb.some(v => v > 255)) continue;
            const key = code === 38 ? "fg" : code === 48 ? "bg" : "under";
            if (mode === 5 && rgb.length === 1) attr[key] = indexed(rgb[0]);
            if (mode === 2 && rgb.length === 3) attr[key] = "rgb(" + rgb + ")";
        }
    }
    ctx.font = (attr.italic ? "italic " : "") + (attr.bold ? "bold " : "") + "15px monospace";
}
function drawCell(c) {
    if (row >= rows || col >= cols) return;
    const x = col++ * cw, y = row * ch;
    const fg = attr.reverse ? attr.bg : attr.fg;
    ctx.fillStyle = attr.reverse ? attr.fg : attr.bg;
    ctx.fillRect(x,y,cw,ch);
    ctx.fillStyle = fg;
    ctx.globalAlpha = attr.faint ? .6 : 1;
    if (c !== " ") ctx.fillText(c,x,y+15,cw);
    if (attr.strike) ctx.fillRect(x,y+10,cw,1);
    ctx.fillStyle = attr.under || fg;
    if (attr.line) ctx.fillRect(x,y+17,cw,1);
    ctx.globalAlpha = 1;
}
function control(sequence, final) {
    const modes = sequence.startsWith("?");
    const args = sequence.slice(modes ? 1 : 0).split(";").map(v => Number(v.split(":")[0]));
    if (modes) {
        if (final !== "h" && final !== "l") return;
        if (args.includes(25)) visible = final === "h";
        if (args.includes(1)) appKeys = final === "h";
        if (args.includes(2004)) bracketed = final === "h";
    } else if (final === "m") style(args);
    else if (final === "H") {
        row = Math.min(rows, (args[0] || 1) - 1);
        col = Math.min(cols, (args[1] || 1) - 1);
    } else if (final === "J" && args[0] === 2) clear();
    else if (final === "K") {
        ctx.fillStyle = paper;
        ctx.fillRect(col*cw,row*ch,(cols-col)*cw,ch);
    }
}
function render(text) {
    for (const c of text) {
        if (c === "\x1b") escape = "\x1b";
        else if (escape === "\x1b") escape = c === "[" ? "[" : "";
        else if (escape) {
            if (/^[0-9:;?]$/.test(c) && escape.length < 128) escape += c;
            else {
                control(escape.slice(1),c);
                escape = "";
            }
        } else if (c >= " ") drawCell(c);
    }
    cursor.hidden = !visible || col >= cols || row >= rows;
    Object.assign(cursor.style,{left:col*cw+"px",top:row*ch+"px",width:cw+"px",height:ch+"px"});
}

const encode = new TextEncoder();
const grid = () => [0,rows,cols >> 8,cols & 255];
const hex = bytes => bytes.map(b => b.toString(16).padStart(2,"0")).join("");
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));
async function post(event, closing = false) {
    const reply = await fetch("/", {method:"POST", mode:"same-origin", redirect:"error",
        headers:{"Content-Type":"application/x-www-form-urlencoded"}, keepalive:closing,
        body:"console=" + event});
    if (reply.status === 401) throw Error("Sign in again to use the console.");
    if (!reply.ok) throw Error("Connection unavailable. Check SSH setup or try again.");
    return reply.text();
}
let current, box;
function stop(message, keepDisplay = false) {
    const link = current;
    current = null;
    if (link && link.token) post("close."+link.token+".",true).catch(() => {});
    document.body.classList.remove("live");
    input.disabled = tools.hidden = detach.hidden = true;
    input.value = "";
    if (link && link.live && !keepDisplay) clear();
    statusLine.textContent = message;
    cursor.hidden = true;
}
function sessions(text) {
    const lines = text ? text.trimEnd().split("\n") : [];
    if (lines.length > 16) throw Error("Invalid session list.");
    const tasks = find("#tasks");
    tasks.replaceChildren();
    for (const line of lines) {
        const match = /^([A-Za-z0-9][A-Za-z0-9._-]{0,31})\t(attached|detached|unavailable)$/.exec(line);
        if (!match) throw Error("Invalid session list.");
        const [,name,state] = match;
        const button = document.createElement("button"), note = document.createElement("small");
        button.textContent = name;
        note.textContent = state === "detached" ? "Attach" : state;
        button.disabled = state !== "detached";
        button.append(note);
        button.onclick = () => connect(box,name);
        tasks.append(button);
    }
    find("#sessions").hidden = false;
    stop(lines.length ? "Choose a detached session." : "No sessions. Start one on the devbox with td-mux new NAME --here.");
}

async function connect(name, task) {
    stop("Connecting…");
    box = name;
    const link = current = {token:"", queue:[], live:false};
    title.textContent = task ? name + " / " + task : name;
    for (const button of document.querySelectorAll("[data-box]"))
        button.setAttribute("aria-pressed",String(button.dataset.box === name));
    find("#sessions").hidden = true;
    detach.hidden = false;
    fit();
    clear();
    let event = "open." + name + "." + hex(task ? [1,task.length,...encode.encode(task),...grid()] : [1,0]);
    const decoder = new TextDecoder();
    const deadline = Date.now() + 20000;
    let list = "";
    try {
        while (current === link) {
            const answer = await post(event);
            if (!/^[0-9a-f]{64}/.test(answer)) throw Error("Invalid console response.");
            link.token = answer.slice(0,64);
            if (current !== link) {
                post("close."+link.token+".",true).catch(() => {});
                return;
            }
            let text = decoder.decode(Uint8Array.from(atob(answer.slice(64)), c => c.charCodeAt(0)),{stream:true});
            if (!link.live && Date.now() > deadline) throw Error("Devbox did not respond.");
            if (!task) {
                list += text;
                if (list.length > 1024) throw Error("Invalid session list.");
                if (list.endsWith("\0")) return sessions(list.slice(0,-1));
            } else if (text) {
                if (!link.live) {
                    if (text[0] === "B") throw Error("Already attached. Detach the other viewer first.");
                    if (text[0] !== "+") throw Error("Attachment refused.");
                    link.live = true;
                    document.body.classList.add("live");
                    tools.hidden = input.disabled = false;
                    fit();
                    queue([71,0,4,...grid()]);
                    visible = appKeys = bracketed = false;
                    escape = "";
                    row = col = 0;
                    style([]);
                    statusLine.textContent = "Connected";
                    input.focus();
                    text = text.slice(1);
                }
                const end = text.search(/[\x00-\x02]/);
                render(end < 0 ? text : text.slice(0,end));
                if (end >= 0) return stop(["Session ended.","Session exited with an error.",
                    "Session opened on another terminal."][text.charCodeAt(end)], true);
            }
            if (!text && !link.queue.length) await Promise.race([wait(140),new Promise(resolve => link.wake = resolve)]);
            event = "io." + link.token + "." + hex(link.queue.splice(0,460));
        }
    } catch (err) {
        if (current === link) stop(err.message + " Select the devbox to reconnect.");
    }
}
function queue(bytes) {
    if (!current || !current.live) return;
    if (current.queue.length + bytes.length > 65536) return stop("Input queue full. Reconnect to continue.");
    current.queue.push(...bytes);
    if (current.wake) current.wake();
}
function type(text) {
    const data = encode.encode(text);
    for (let i = 0; i < data.length; i += 4096) {
        const part = data.subarray(i,i+4096);
        queue([75,part.length >> 8,part.length & 255,...part]);
    }
}
const special = {Enter:"\r",Tab:"\t",Escape:"\x1b",Backspace:"\x7f",Interrupt:"\x03",
    Insert:"\x1b[2~",Delete:"\x1b[3~",PageUp:"\x1b[5~",PageDown:"\x1b[6~",
    F1:"\x1bOP",F2:"\x1bOQ",F3:"\x1bOR",F4:"\x1bOS",F5:"\x1b[15~",F6:"\x1b[17~",
    F7:"\x1b[18~",F8:"\x1b[19~",F9:"\x1b[20~",F10:"\x1b[21~",F11:"\x1b[23~",F12:"\x1b[24~"};
const arrows = {ArrowUp:"A",ArrowDown:"B",ArrowRight:"C",ArrowLeft:"D",Home:"H",End:"F"};
function key(name) {
    if (Object.hasOwn(arrows,name)) return (appKeys ? "\x1bO" : "\x1b[") + arrows[name];
    return Object.hasOwn(special,name) ? special[name] : "";
}
input.onkeydown = e => {
    if (e.metaKey || e.isComposing || e.getModifierState("AltGraph")) return;
    let data = key(e.key);
    if (e.ctrlKey && e.key.length === 1) {
        if (e.shiftKey && /[cv]/i.test(e.key)) return;
        const code = e.key.toUpperCase().charCodeAt(0);
        if (code === 32 || (code >= 64 && code <= 95)) data = String.fromCharCode(code & 31);
    } else if (e.altKey && e.key.length === 1) data = "\x1b" + e.key;
    else if (e.shiftKey && e.key === "Tab") data = "\x1b[Z";
    if (data) {
        e.preventDefault();
        type(data);
    }
};
input.oninput = input.oncompositionend = e => {
    if (e.isComposing) return;
    type(input.value);
    input.value = "";
};
input.onpaste = e => {
    e.preventDefault();
    const text = e.clipboardData.getData("text/plain");
    if (text.length > 60000 || encode.encode(text).length > 60000) {
        statusLine.textContent = "Paste too long (60 KB maximum).";
        return;
    }
    type(bracketed ? "\x1b[200~" + text + "\x1b[201~" : text);
};
for (const button of document.querySelectorAll("[data-box]"))
    button.onclick = () => connect(button.dataset.box);
for (const button of tools.querySelectorAll("button")) button.onclick = () => {
    if (button.dataset.page) queue([button.dataset.page.charCodeAt(0),0,0]);
    else type(key(button.dataset.key));
    input.focus();
};
detach.onclick = () => stop("Detached. Select the devbox to refresh.");
screenBox.onclick = () => input.focus();
new ResizeObserver(() => {
    if (fit()) queue([71,0,4,...grid()]);
}).observe(screenBox);
window.addEventListener("pagehide", () => { stop("Disconnected."); clear(); });
