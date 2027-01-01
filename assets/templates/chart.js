// Chart runner for `tg chart`, driven by messages over `window.tgk`:
//
//   { option, source, theme, renderer, background, still }
//       Creates or replaces the chart via charts.js from a JSON `option` object or a JS `source`
//       snippet that assigns `option` (with `myChart`, `echarts`, and `app` in scope). Emits
//       `{ drawn: true }` after the first frame, calls `tgk.rendered()` on ECharts' `finished`
//       event, and reports failures via `tgk.error`.
//
//   { update }
//       Live chart update: merges into ECharts via `setOption`, or handles
//       `{ appendData: { seriesIndex, data } }`. Replies `{ failed: "..." }` on error.
//       An update sent with an `id` is also answered with `{ shown: id }` once it's on screen.
//
//   { done }
//       Signals end of live updates; replies `{ done: true }` once the final frame settles
//       (or after `LONGEST_ANIMATION` ms for infinite animations like effect ripples).
//
// SPDX-License-Identifier: MIT

(() => {
    "use strict";
    const LONGEST_ANIMATION = 5000;
    let chart = null;

    const create = (spec) => {
        appendable = null;
        chart?.dispose();
        chart = tgkCharts.init(document.getElementById("chart"), spec);
        let option = spec.option;
        if (typeof spec.source === "string") {
            const run = new Function(
                "myChart",
                "echarts",
                "app",
                `${spec.source}\n;return typeof option === "undefined" ? undefined : option;`,
            );
            option = run(chart, echarts, {});
        }
        if (option === null || typeof option !== "object") {
            throw new Error("chart script did not assign an option object");
        }
        chart.on("finished", function rendered() {
            chart.off("finished", rendered);
            tgk.rendered();
        });
        chart.setOption(option);
    };

    // ECharts' native `appendData` is designed for `large: true` scatter/lines series; it does not
    // rescale axes or redraw standard line series. For everything else, we concatenate and call
    // `setOption` so axes and lines update smoothly.
    const APPENDED_BY_ECHARTS = new Set(["scatter", "lines"]);

    // Cached series/dataset arrays for repeated appends (avoiding repeated full `getOption()`
    // copies); invalidated whenever a non-append update runs.
    let appendable = null;

    const known = () => {
        if (appendable === null) {
            const option = chart.getOption();
            appendable = {
                series: Array.isArray(option.series) ? option.series : [],
                datasets: Array.isArray(option.dataset) ? option.dataset : [],
            };
        }
        return appendable;
    };

    const append = ({ seriesIndex = 0, data }) => {
        if (!Array.isArray(data)) {
            throw new Error("appendData requires an array for data");
        }
        const { series, datasets } = known();
        const target = series[seriesIndex];
        if (target === undefined) {
            throw new Error(`appendData: series ${seriesIndex} does not exist`);
        }
        if (target.large === true && APPENDED_BY_ECHARTS.has(target.type)) {
            chart.appendData({ seriesIndex, data });
            return;
        }
        // Empty `{}` placeholders leave sibling series/datasets unchanged during index merge.
        const only = (items, index, patch) => items.map((_, at) => (at === index ? patch : {}));
        if (Array.isArray(target.data)) {
            target.data = target.data.concat(data);
            chart.setOption({ series: only(series, seriesIndex, { data: target.data }) });
            return;
        }
        const datasetIndex = target.datasetIndex ?? 0;
        const dataset = datasets[datasetIndex];
        if (!Array.isArray(dataset?.source)) {
            throw new Error(
                `appendData: series ${seriesIndex} has no data array or dataset source to append to`,
            );
        }
        dataset.source = dataset.source.concat(data);
        chart.setOption({ dataset: only(datasets, datasetIndex, { source: dataset.source }) });
    };

    const update = (change) => {
        if (chart === null) {
            throw new Error("received update before chart was created");
        }
        if (change !== null && typeof change === "object" && change.appendData !== undefined) {
            append(change.appendData);
        } else {
            appendable = null;
            chart.setOption(change);
        }
    };

    // Canvases are painted in another process, which can take much longer than the frames `_settle`
    // waits for. Reading a pixel waits for that.
    const painted = () => {
        for (const canvas of document.querySelectorAll("canvas")) {
            try {
                canvas.getContext("2d").getImageData(0, 0, 1, 1);
            } catch {
                // Images from other sites make a canvas unreadable.
            }
        }
    };

    const isObject = (message) => message !== null && typeof message === "object";

    tgk.onmessage = (message) => {
        if (isObject(message) && "update" in message) {
            try {
                update(message.update);
            } catch (error) {
                tgk.postMessage({ failed: String(error) });
            }
            if (message.id !== undefined) {
                // Tell tg once the change is on screen.
                tgkCharts.whenDrawn(async () => {
                    painted();
                    await tgk._settle();
                    tgk.postMessage({ shown: message.id });
                });
            }
        } else if (isObject(message) && message.done) {
            let answered = false;
            const answer = () => {
                if (!answered) {
                    answered = true;
                    tgk.postMessage({ done: true });
                }
            };
            setTimeout(answer, LONGEST_ANIMATION);
            tgkCharts.whenDrawn(answer);
        } else {
            try {
                create(message);
            } catch (error) {
                // Report only the error message; the stack trace only points into our eval wrapper.
                tgk.error(String(error));
            }
        }
    };
})();
