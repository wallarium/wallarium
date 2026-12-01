"use strict";
// First-party diagnostic only. No authored wallpaper source is copied or modified.
(() => {
    const canvas = document.getElementById("output");
    const reportCanvas = document.getElementById("report");
    const reportContext = reportCanvas.getContext("2d", {alpha: false});
    const report = {schema: 1, outcome: "starting", context: "none", attempts: [],
        extensions: {}, formats: [], selected: {}, shader: [], samples: [], error: 0};
    function publish() {
        let data = new TextEncoder().encode(JSON.stringify(report));
        // 2048 bytes total: magic(4), length(2), payload, FNV-1a(4).
        if (data.length > 2038) {
            data = new TextEncoder().encode(JSON.stringify({schema: 1,
                outcome: "diagnostic-overflow", context: report.context}));
        }
        const bytes = new Uint8Array(2048);
        bytes.set([87, 71, 76, 49, data.length >>> 8, data.length & 255]);
        bytes.set(data, 6);
        let hash = 2166136261;
        for (const byte of data) hash = Math.imul(hash ^ byte, 16777619) >>> 0;
        for (let i = 0; i < 4; ++i) bytes[6 + data.length + i] = hash >>> (24 - 8 * i);
        const image = reportContext.createImageData(128, 128);
        for (let pixel = 0; pixel < 128 * 128; ++pixel) {
            const bit = (bytes[pixel >>> 3] >>> (7 - (pixel & 7))) & 1;
            image.data.set([bit * 255, bit * 255, bit * 255, 255], pixel * 4);
        }
        reportContext.putImageData(image, 0, 0);
    }
    try {
        // Same context request attributes as selected case 2e622. No runtime flags.
        const attributes = {alpha: true, depth: false, stencil: false,
            antialias: false, preserveDrawingBuffer: false};
        let gl = null;
        for (const name of ["webgl2", "webgl", "experimental-webgl"]) {
            gl = canvas.getContext(name, attributes);
            report.attempts.push({name, available: !!gl});
            if (gl) { report.context = name; break; }
        }
        if (!gl) { report.outcome = "no-context"; publish(); return; }
        const boundedParameter = (kind, cap) => String(gl.getParameter(kind)).slice(0, cap);
        const debug = gl.getExtension("WEBGL_debug_renderer_info");
        report.gpu = {vendor: boundedParameter(gl.VENDOR, 64),
            renderer: boundedParameter(gl.RENDERER, 96), debug: !!debug,
            unmaskedVendor: debug ? boundedParameter(debug.UNMASKED_VENDOR_WEBGL, 64) : null,
            unmaskedRenderer: debug ? boundedParameter(debug.UNMASKED_RENDERER_WEBGL, 160) : null};
        const webgl2 = report.context === "webgl2";
        report.version = String(gl.getParameter(gl.VERSION)).slice(0, 100);
        report.shadingLanguage = String(gl.getParameter(gl.SHADING_LANGUAGE_VERSION)).slice(0, 100);
        const half = webgl2 ? null : gl.getExtension("OES_texture_half_float");
        const color = webgl2 ? gl.getExtension("EXT_color_buffer_float") : null;
        const linearName = webgl2 ? "OES_texture_float_linear" : "OES_texture_half_float_linear";
        const linear = gl.getExtension(linearName);
        report.extensions["OES_texture_half_float"] = !!half;
        report.extensions["EXT_color_buffer_float"] = !!color;
        report.extensions[linearName] = !!linear;
        report.linearFiltering = !!linear;
        report.authoredShadingBloomDowngrade = !linear;
        if (!webgl2 && !half) { report.outcome = "no-half-float-type"; publish(); return; }
        const type = webgl2 ? gl.HALF_FLOAT : half.HALF_FLOAT_OES;
        const formats = webgl2 ? [["RGBA16F", gl.RGBA16F, gl.RGBA],
            ["RG16F", gl.RG16F, gl.RG], ["R16F", gl.R16F, gl.RED]] : [["RGBA", gl.RGBA, gl.RGBA]];
        function target(name, internal, format) {
            const texture = gl.createTexture();
            const framebuffer = gl.createFramebuffer();
            if (!texture || !framebuffer) throw new Error("target allocation failed");
            gl.bindTexture(gl.TEXTURE_2D, texture);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
            gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
            gl.texImage2D(gl.TEXTURE_2D, 0, internal, 128, 32, 0, format, type, null);
            gl.bindFramebuffer(gl.FRAMEBUFFER, framebuffer);
            gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, texture, 0);
            const status = gl.checkFramebufferStatus(gl.FRAMEBUFFER);
            const error = gl.getError();
            report.formats.push({name, internal, format, type, status, error});
            return {texture, framebuffer, supported: status === gl.FRAMEBUFFER_COMPLETE && error === gl.NO_ERROR};
        }
        const targets = formats.map(format => target(...format));
        const rgba = targets[0];
        report.selected.rgba = rgba.supported ? formats[0][0] : null;
        report.selected.rg = webgl2 ? (targets[1].supported ? "RG16F" : report.selected.rgba) : report.selected.rgba;
        report.selected.r = webgl2 ? (targets[2].supported ? "R16F" : report.selected.rg) : report.selected.rgba;
        if (!rgba.supported) { report.outcome = "no-half-float-render-target"; publish(); return; }
        const header = webgl2 ? "#version 300 es\n" : "";
        const vertex = header + (webgl2 ? "in" : "attribute") + " vec2 position;\n" +
            (webgl2 ? "out" : "varying") + " vec2 uv;\nvoid main(){uv=position*.5+.5;gl_Position=vec4(position,0.,1.);}";
        function program(sample) {
            const fragment = header + "precision mediump float;\n" +
                (webgl2 ? "in" : "varying") + " vec2 uv;\n" +
                (sample ? "uniform sampler2D source;\n" : "") +
                (webgl2 ? "out vec4 result;\n" : "") + "void main(){" +
                (webgl2 ? "result" : "gl_FragColor") + "=" +
                (sample ? (webgl2 ? "texture" : "texture2D") + "(source,uv)" : "vec4(0.,1.,0.,1.)") + ";}";
            const shaders = [[gl.VERTEX_SHADER, vertex], [gl.FRAGMENT_SHADER, fragment]].map(([kind, source]) => {
                const shader = gl.createShader(kind);
                if (!shader) throw new Error("shader allocation failed");
                gl.shaderSource(shader, source);
                gl.compileShader(shader);
                const ok = !!gl.getShaderParameter(shader, gl.COMPILE_STATUS);
                report.shader.push({kind, sample, ok, log: String(gl.getShaderInfoLog(shader) || "").slice(0, 96)});
                if (!ok) throw new Error("shader compilation failed");
                return shader;
            });
            const result = gl.createProgram();
            if (!result) throw new Error("program allocation failed");
            for (const shader of shaders) gl.attachShader(result, shader);
            gl.linkProgram(result);
            const ok = !!gl.getProgramParameter(result, gl.LINK_STATUS);
            report.shader.push({sample, link: true, ok, log: String(gl.getProgramInfoLog(result) || "").slice(0, 96)});
            for (const shader of shaders) gl.deleteShader(shader);
            if (!ok) throw new Error("program link failed");
            return result;
        }
        const green = program(false);
        const sample = program(true);
        const buffer = gl.createBuffer();
        if (!buffer) throw new Error("vertex allocation failed");
        gl.bindBuffer(gl.ARRAY_BUFFER, buffer);
        gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 3, -1, -1, 3]), gl.STATIC_DRAW);
        function draw(program) {
            gl.useProgram(program);
            const location = gl.getAttribLocation(program, "position");
            if (location < 0) throw new Error("position attribute missing");
            gl.enableVertexAttribArray(location);
            gl.vertexAttribPointer(location, 2, gl.FLOAT, false, 0, 0);
            gl.drawArrays(gl.TRIANGLES, 0, 3);
        }
        gl.disable(gl.DITHER);
        gl.disable(gl.BLEND);
        gl.viewport(0, 0, 128, 32);
        gl.bindFramebuffer(gl.FRAMEBUFFER, rgba.framebuffer);
        gl.clearColor(1, 0, 0, 1);
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.enable(gl.SCISSOR_TEST);
        gl.scissor(64, 0, 64, 32);
        draw(green);
        gl.disable(gl.SCISSOR_TEST);
        function display() {
            gl.bindFramebuffer(gl.FRAMEBUFFER, null);
            gl.activeTexture(gl.TEXTURE0);
            gl.bindTexture(gl.TEXTURE_2D, rgba.texture);
            gl.useProgram(sample);
            gl.uniform1i(gl.getUniformLocation(sample, "source"), 0);
            draw(sample);
        }
        display();
        for (const x of [16, 96]) {
            const pixel = new Uint8Array(4);
            gl.readPixels(x, 16, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, pixel);
            report.samples.push(Array.from(pixel));
        }
        report.error = gl.getError();
        report.outcome = report.error === gl.NO_ERROR ? "rendered" : "gl-error";
        publish();
        // preserveDrawingBuffer remains false. Redraw the SAME initialized half-float
        // target for bounded observation; no animation timing/readiness assertion.
        const deadline = performance.now() + 20000;
        let frames = 0;
        function animate() {
            if (++frames > 1200 || performance.now() >= deadline) return;
            display();
            requestAnimationFrame(animate);
        }
        requestAnimationFrame(animate);
    } catch (error) {
        report.outcome = "exception";
        report.failure = String(error).slice(0, 120);
        publish();
    }
})();
