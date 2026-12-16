const button = document.querySelector("button");
const title = document.querySelector("title");
const total = document.querySelector("#total");
const status = document.querySelector("#status");
const chart = document.querySelector("canvas");
const paint = chart.getContext("2d");

let db, worker;
let panels = 0;
let busy = true;

function show(estimate, restored) {
    if (estimate) {
        panels = estimate.panels;
        const cell = chart.getBoundingClientRect().width / estimate.hours.length;
        paint.clearRect(0, 0, chart.width, chart.height);
        paint.fillStyle = restored ? "#138059" : "#1e8cdc";
        estimate.hours.forEach((energy, i) => {
            const height = energy * 6;
            paint.fillRect(i * cell + 10, chart.height - height, cell - 20, height);
        });
        total.textContent = estimate.total + " Wh / " + panels + (panels === 1 ? " panel" : " panels");
        status.textContent = restored ? "Restored estimate" : "Saved estimate";
    } else {
        paint.fillStyle = "#d6e7f8";
        paint.fillRect(0, chart.height - 2, chart.width, 2);
        total.textContent = "No panels yet";
    }
    button.textContent = panels === 4 ? "Start again with one panel" : "Add a panel";
    title.textContent = (restored && estimate ? "Restored " : "") + total.textContent;
    busy = false;
}

function read(restored) {
    const tx = db.transaction("plans");
    const get = tx.objectStore("plans").get("latest");
    get.onsuccess = () => show(get.result, restored);
}

function save(event) {
    const tx = db.transaction("plans", "readwrite");
    tx.objectStore("plans").put(event.data, "latest");
    tx.oncomplete = () => read(false);
}

const open = indexedDB.open("solar", 1);
open.onupgradeneeded = () => open.result.createObjectStore("plans");
open.onsuccess = () => {
    db = open.result;
    read(true);
};

button.addEventListener("click", () => {
    if (busy) return;
    busy = true;
    if (!worker) {
        worker = new Worker("estimate.js");
        worker.onmessage = save;
    }
    worker.postMessage(panels % 4 + 1);
});
