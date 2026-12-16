import { cents, pears } from "../model.js";

export function describe() {
  const subtotal = cents * pears;
  const whole = Math.floor(subtotal / 100);
  const fraction = String(subtotal % 100).padStart(2, "0");
  const unit = pears === 1 ? "pear" : "pears";
  return pears + " " + unit + " / $" + whole + "." + fraction;
}
