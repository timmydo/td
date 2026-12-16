// Watt-hours per panel under the four sample hours of light.
const sunlight = [2, 5, 4, 3];
onmessage = event => {
    const panels = event.data;
    const hours = sunlight.map(value => panels * value);
    postMessage({ panels, hours, total: hours.reduce((sum, n) => sum + n, 0) });
};
