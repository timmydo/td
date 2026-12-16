import { add } from "./model.js";
import { describe } from "./components/total.js";

const title = document.querySelector("title");
const total = document.querySelector("#total");
function render() {
  title.textContent = total.textContent = describe();
}
document.querySelector("button").addEventListener("click", () => {
  add();
  render();
});
render();
