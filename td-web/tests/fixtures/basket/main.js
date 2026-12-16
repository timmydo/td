import { add, pears } from "./model.js";
import { describe } from "./components/total.js";

const title = document.querySelector("title");
const total = document.querySelector("#total");
function render(rewards = "") {
  title.textContent = total.textContent = describe() + rewards;
}
document.querySelector("button").addEventListener("click", async () => {
  add();
  if (pears < 2) return render();
  const { points } = await import("./components/rewards.js");
  render(" (" + points() + " points)");
});
render();
