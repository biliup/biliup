// Shared WebGL2 shader/texture/FBO helpers for GpuCompositor and FxRenderer.

export interface GlTarget {
  readonly tex: WebGLTexture;
  readonly fbo: WebGLFramebuffer;
  w: number;
  h: number;
}

export function webgl2Available(): boolean {
  try {
    return !!document.createElement("canvas").getContext("webgl2");
  } catch {
    return false;
  }
}

export function compileProgram(
  gl: WebGL2RenderingContext,
  vsSrc: string,
  fsSrc: string,
  label: string,
  bindPos0 = false,
): WebGLProgram {
  const compile = (type: number, source: string) => {
    const s = gl.createShader(type)!;
    gl.shaderSource(s, source);
    gl.compileShader(s);
    if (!gl.getShaderParameter(s, gl.COMPILE_STATUS)) {
      const info = gl.getShaderInfoLog(s);
      gl.deleteShader?.(s);
      throw new Error(`${label}: ${info}`);
    }
    return s;
  };
  const vs = compile(gl.VERTEX_SHADER, vsSrc);
  let fs: WebGLShader;
  try {
    fs = compile(gl.FRAGMENT_SHADER, fsSrc);
  } catch (err) {
    gl.deleteShader?.(vs);
    throw err;
  }
  const program = gl.createProgram()!;
  gl.attachShader(program, vs);
  gl.attachShader(program, fs);
  if (bindPos0) gl.bindAttribLocation(program, 0, "aPos");
  gl.linkProgram(program);
  gl.deleteShader?.(vs);
  gl.deleteShader?.(fs);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    const info = gl.getProgramInfoLog(program);
    gl.deleteProgram?.(program);
    throw new Error(`${label}: ${info}`);
  }
  return program;
}

export function setTexture2dParams(gl: WebGL2RenderingContext, filter: number) {
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, filter);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, filter);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
  gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
}

export function createTexture2d(gl: WebGL2RenderingContext, filter: number, unit?: number): WebGLTexture {
  const tex = gl.createTexture()!;
  if (unit !== undefined) gl.activeTexture(unit);
  gl.bindTexture(gl.TEXTURE_2D, tex);
  setTexture2dParams(gl, filter);
  return tex;
}

export function resizeRgba8Fbo(gl: WebGL2RenderingContext, target: GlTarget, w: number, h: number) {
  target.w = w;
  target.h = h;
  gl.activeTexture(gl.TEXTURE0);
  gl.bindTexture(gl.TEXTURE_2D, target.tex);
  gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, w, h, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
  setTexture2dParams(gl, gl.LINEAR);
  gl.bindFramebuffer(gl.FRAMEBUFFER, target.fbo);
  gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, target.tex, 0);
}
