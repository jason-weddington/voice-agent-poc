import type { VoiceState } from "./types";

const MAX_CANVAS_PX = 1050;
const PLUME_COUNT = 48;
const PLUME_STEPS = 36;
const PLUME_THREADS = 8;

const FULLSCREEN_VERT_SRC = `#version 300 es
void main(){gl_Position=vec4(float((gl_VertexID<<1)&2)*2.-1.,float(gl_VertexID&2)*2.-1.,0.,1.);}`;

const ORB_FRAG_SRC = `#version 300 es
precision highp float;
out vec4 color;
uniform float t,size,focus,listen,level,reply;
uniform float bands[32];
float hash(vec2 p){
 vec3 q=fract(p.xyx*vec3(.1031,.1030,.0973));q+=dot(q,q.yzx+33.33);return fract((q.x+q.y)*q.z);
}
float n(vec2 p){
 vec2 i=floor(p),f=fract(p);f=f*f*(3.-2.*f);
 return mix(mix(hash(i),hash(i+vec2(1,0)),f.x),mix(hash(i+vec2(0,1)),hash(i+1.),f.x),f.y);
}
float fb(vec2 p){
 float s=0.,a=.52;
 for(int i=0;i<5;i++){s+=a*n(p);p=mat2(1.65,1.22,-1.22,1.65)*p+7.4;a*=.5;}
 return s;
}
vec3 fire(float x){
 return vec3(smoothstep(.01,.57,x),.84*pow(max(x-.34,0.),1.65),.32*pow(max(x-.83,0.),2.));
}
void main(){
 vec2 uv=(gl_FragCoord.xy/size-.5)*4.05;
 float R=1.-.30*focus+.018*listen+.045*level+.004*sin(t*1.35);
 float r=length(uv),d=r-R;
 vec2 dir=uv/max(r,.0001);
 float edge=fb(dir*4.2+vec2(.24,-.33)*t);
 d-=R*(.26*(edge-.49)+.075*(n(dir*22.+t*.49)-.5));
 float a=atan(dir.y,dir.x),v=(a/6.2831853+.5)*32.;
 int k=int(v)%32;
 float wave=mix(bands[k],bands[(k+1)%32],smoothstep(0.,1.,fract(v)));
 float pulse=level*(.23+.77*wave);

 float jitter=focus*.009*sin(43.*t+19.*a);
 float h=(.21+.082*listen-.14*focus+.028*reply+.46*pulse)*(.35+1.06*n(dir*5.+vec2(t*.39,-t*.24)));
 float y=(d+jitter)/clamp(h,.04,.68);
 vec3 col=vec3(0.);
 if(d<.085){
  vec3 normal=vec3(uv/R,sqrt(max(0.,1.-r*r/(1.32*R*R))));
  float rot=.23*sin(.15*t);
  vec2 p=vec2(normal.x*cos(rot)+normal.z*sin(rot),normal.y)*3.7;
  p.x+=.35*(normal.z*cos(rot)-normal.x*sin(rot));
  vec2 flow=vec2(fb(p+.11*t),fb(p+17.-.08*t));
  vec2 q=p+1.14*flow+.009*focus*sin(19.*p.yx+t*13.);
  float cells=fb(q*1.8-t*.085);
  float ridges=abs(fb(q*4.3+cells*3.+t*.13)-.49);
  float fine=fb(q*17.+flow*9.);
  float lace=1.-smoothstep(0.,.052,ridges);
  float heat=-.13+.76*cells+.22*fine+.25*lace+.54*smoothstep(.55,.84,cells)+.12*focus+.055*level;

  col=fire(heat)*(1.-smoothstep(-.14,.085,d));
 }
 if(d>-.17 && y<1.65){
  float z=max(y,0.);
  vec2 wind=dir*(5.+z*.45)-t*.32;
  float bend=(n(wind)-.5)*z*.54+.075*z*(fb(dir*8.+z*.94-t*.36)-.5);
  vec2 strand=dir+vec2(-dir.y,dir.x)*bend;
  vec2 field=strand*16.-dir*z*2.+vec2(t*.71,t*.47);
  float curls=fb(field+fb(field*.54+t*.4)*3.);
  float strands=fb(strand*64.+curls*5.-dir*z*4.+t*.8);
  float veil=1.-smoothstep(.0,.085,abs(strands-.53));
  float f=(curls*.73+strands*.41)-.23-z*.51;
  float thin=(.09+.91*veil)*smoothstep(.22,.74,curls)*(1.-smoothstep(.13,1.24,z));
  col+=vec3(1.,.23,.02)*thin*.83*smoothstep(-.17,.03,d);
  col+=.48*fire(max(0.,f)*2.18)*smoothstep(-.17,.03,d)*(1.-smoothstep(.74,.94,d));
 }
 if(d>.03 && d<.8){
  for(int i=0;i<36;i++){
   float id=float(i),age=fract(t*(.22+.15*hash(vec2(id,2)))+hash(vec2(id,3)));
   float angle=id*2.4+age*.19+floor(t*(.22+.15*hash(vec2(id,2)))+hash(vec2(id,3)))*5.;
   vec2 e=vec2(cos(angle),sin(angle))*(1.+age*.63);
   col+=vec3(1.5,.45,.04)*(1.-smoothstep(0.,.008,length(uv-e)))*sin(age*3.14159)*(1.-focus);
  }
 }
 color=vec4(col,1.);
}`;

const PLUME_VERT_SRC = `#version 300 es
layout(location=0) in vec4 point;
out vec2 energy;
void main(){gl_Position=vec4(point.xy/2.025,0.,1.);energy=point.zw;}`;

const PLUME_FRAG_SRC = `#version 300 es
precision highp float;
in vec2 energy;
out vec4 c;
void main(){float f=energy.x*pow(max(0.,1.-abs(energy.y)),2.);c=vec4(vec3(1.,.225,.019)*f,0.);}`;

interface PlumeJet {
  start: number;
  life: number;
  a: number;
  len: number;
  bend: number;
  curl: number;
  phase: number;
  width: number;
  freq: number;
}

interface OrbUniformLocations {
  size: WebGLUniformLocation | null;
  t: WebGLUniformLocation | null;
  focus: WebGLUniformLocation | null;
  listen: WebGLUniformLocation | null;
  level: WebGLUniformLocation | null;
  reply: WebGLUniformLocation | null;
  bands: WebGLUniformLocation | null;
}

export interface SolarOrbHandle {
  setState(next: VoiceState): void;
  setSpeakerRms(rms: number): void;
  dispose(): void;
}

export interface SolarOrbOptions {
  canvas: HTMLCanvasElement;
  initialState: VoiceState;
  initialSpeakerRms: number;
  onError: (message: string) => void;
}

function sanitizeRms(rms: number): number {
  return Number.isFinite(rms) && rms >= 0 ? rms : 0;
}

function createPlume(initial: boolean): PlumeJet {
  const rand = Math.random;
  const life = 1.1 + rand() * 3.5;
  return {
    start: initial ? -life * rand() : 0,
    life,
    a: rand() * 6.283185,
    len: 0.15 + 0.39 * rand() ** 2,
    bend: (rand() - 0.5) * 3.6,
    curl: (rand() - 0.5) * 6.4,
    phase: rand() * 6.28,
    width: 0.025 + 0.085 * rand(),
    freq: 3 + rand() * 6,
  };
}

function compileShader(
  gl: WebGL2RenderingContext,
  type: number,
  source: string,
  label: string,
): { shader: WebGLShader | null; error: string | null } {
  const shader = gl.createShader(type);
  if (!shader) {
    return { shader: null, error: `Failed to allocate ${label} shader.` };
  }
  gl.shaderSource(shader, source);
  gl.compileShader(shader);
  if (!gl.getShaderParameter(shader, gl.COMPILE_STATUS)) {
    const log = gl.getShaderInfoLog(shader) ?? `Failed to compile ${label} shader.`;
    gl.deleteShader(shader);
    return { shader: null, error: log };
  }
  return { shader, error: null };
}

function createProgram(
  gl: WebGL2RenderingContext,
  vertSource: string,
  fragSource: string,
  label: string,
): {
  program: WebGLProgram | null;
  shaders: WebGLShader[];
  error: string | null;
} {
  const vert = compileShader(gl, gl.VERTEX_SHADER, vertSource, `${label} vertex`);
  if (!vert.shader) {
    return {
      program: null,
      shaders: [],
      error: vert.error ?? `Failed to compile ${label} vertex shader.`,
    };
  }
  const frag = compileShader(
    gl,
    gl.FRAGMENT_SHADER,
    fragSource,
    `${label} fragment`,
  );
  if (!frag.shader) {
    gl.deleteShader(vert.shader);
    return {
      program: null,
      shaders: [],
      error: frag.error ?? `Failed to compile ${label} fragment shader.`,
    };
  }
  const program = gl.createProgram();
  if (!program) {
    gl.deleteShader(vert.shader);
    gl.deleteShader(frag.shader);
    return { program: null, shaders: [], error: `Failed to allocate ${label} program.` };
  }
  gl.attachShader(program, vert.shader);
  gl.attachShader(program, frag.shader);
  gl.linkProgram(program);
  if (!gl.getProgramParameter(program, gl.LINK_STATUS)) {
    const log = gl.getProgramInfoLog(program) ?? `Failed to link ${label} program.`;
    gl.deleteProgram(program);
    gl.deleteShader(vert.shader);
    gl.deleteShader(frag.shader);
    return { program: null, shaders: [], error: log };
  }
  return { program, shaders: [vert.shader, frag.shader], error: null };
}

export function createSolarOrb(options: SolarOrbOptions): SolarOrbHandle {
  const { canvas, onError } = options;
  let state: VoiceState = options.initialState;
  let speakerRms = state === "speaking" ? sanitizeRms(options.initialSpeakerRms) : 0;

  let disposed = false;
  let failed = false;
  let rafId: number | null = null;
  let resizeObserver: ResizeObserver | null = null;

  const shadersToDelete: WebGLShader[] = [];
  let orbProgram: WebGLProgram | null = null;
  let plumeProgram: WebGLProgram | null = null;
  let vao: WebGLVertexArrayObject | null = null;
  let mesh: WebGLBuffer | null = null;
  let gl: WebGL2RenderingContext | null = null;

  const cleanupResources = (): void => {
    if (rafId !== null) {
      cancelAnimationFrame(rafId);
      rafId = null;
    }
    if (resizeObserver !== null) {
      resizeObserver.disconnect();
      resizeObserver = null;
    }
    if (gl) {
      if (mesh) {
        gl.deleteBuffer(mesh);
        mesh = null;
      }
      if (vao) {
        gl.deleteVertexArray(vao);
        vao = null;
      }
      if (orbProgram) {
        gl.deleteProgram(orbProgram);
        orbProgram = null;
      }
      if (plumeProgram) {
        gl.deleteProgram(plumeProgram);
        plumeProgram = null;
      }
      for (const shader of shadersToDelete) {
        gl.deleteShader(shader);
      }
      shadersToDelete.length = 0;
    }
  };

  const fail = (message: string): void => {
    if (failed || disposed) {
      return;
    }
    failed = true;
    console.error("[voice-agent/orb]", message);
    cleanupResources();
    onError(message);
  };

  const handleContextLost = (event: Event): void => {
    event.preventDefault();
    fail("WebGL 2 rendering context was lost.");
  };

  canvas.addEventListener("webglcontextlost", handleContextLost);

  const noopDispose = (): void => {
    if (disposed) {
      return;
    }
    disposed = true;
    canvas.removeEventListener("webglcontextlost", handleContextLost);
    cleanupResources();
  };

  gl = canvas.getContext("webgl2", { alpha: false, antialias: false });
  if (!gl) {
    fail(
      "WebGL 2 is unavailable in this view. Enable graphics acceleration and try again.",
    );
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      dispose: noopDispose,
    };
  }

  const orbBuild = createProgram(gl, FULLSCREEN_VERT_SRC, ORB_FRAG_SRC, "orb");
  if (!orbBuild.program) {
    fail(orbBuild.error ?? "Failed to initialize orb shader program.");
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      dispose: noopDispose,
    };
  }
  orbProgram = orbBuild.program;
  shadersToDelete.push(...orbBuild.shaders);

  const plumeBuild = createProgram(gl, PLUME_VERT_SRC, PLUME_FRAG_SRC, "plume");
  if (!plumeBuild.program) {
    fail(plumeBuild.error ?? "Failed to initialize plume shader program.");
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      dispose: noopDispose,
    };
  }
  plumeProgram = plumeBuild.program;
  shadersToDelete.push(...plumeBuild.shaders);

  const loc: OrbUniformLocations = {
    size: gl.getUniformLocation(orbProgram, "size"),
    t: gl.getUniformLocation(orbProgram, "t"),
    focus: gl.getUniformLocation(orbProgram, "focus"),
    listen: gl.getUniformLocation(orbProgram, "listen"),
    level: gl.getUniformLocation(orbProgram, "level"),
    reply: gl.getUniformLocation(orbProgram, "reply"),
    bands: gl.getUniformLocation(orbProgram, "bands"),
  };

  vao = gl.createVertexArray();
  mesh = gl.createBuffer();
  if (!vao || !mesh) {
    fail("Failed to allocate WebGL 2 geometry buffers.");
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      dispose: noopDispose,
    };
  }

  gl.bindVertexArray(vao);
  gl.bindBuffer(gl.ARRAY_BUFFER, mesh);
  gl.enableVertexAttribArray(0);
  gl.vertexAttribPointer(0, 4, gl.FLOAT, false, 0, 0);
  gl.bindVertexArray(null);

  const verts = new Float32Array(
    PLUME_COUNT * PLUME_THREADS * (PLUME_STEPS + 2) * 8,
  );
  const jets: PlumeJet[] = Array.from({ length: PLUME_COUNT }, () =>
    createPlume(true),
  );
  const bands = new Float32Array(32);
  const offset = Math.random() * 120;

  let focusAmount = 0;
  let listenAmount = 0;
  let amp = 0;
  let sustained = 0;
  let replyAmount = 0;
  let lastSec: number | null = null;
  let currentSize = 0;

  const resize = (): void => {
    if (disposed || failed || !gl || !orbProgram) {
      return;
    }
    const width = canvas.clientWidth;
    if (width <= 0) {
      return;
    }
    const dpr = window.devicePixelRatio || 1;
    const s = Math.min(MAX_CANVAS_PX, Math.round(width * dpr));
    if (s <= 0) {
      return;
    }
    currentSize = s;
    if (canvas.width !== s || canvas.height !== s) {
      canvas.width = s;
      canvas.height = s;
    }
    gl.viewport(0, 0, s, s);
    gl.useProgram(orbProgram);
    gl.uniform1f(loc.size, s);
  };

  const drawWisps = (t: number): void => {
    if (!gl || !plumeProgram || !orbProgram || !vao || !mesh) {
      return;
    }
    let pos = 0;
    const R =
      1 -
      0.3 * focusAmount +
      0.018 * listenAmount +
      0.045 * amp +
      0.004 * Math.sin((t + offset) * 1.35);

    const add = (x: number, y: number, e: number, s: number): void => {
      verts[pos++] = x;
      verts[pos++] = y;
      verts[pos++] = e;
      verts[pos++] = s;
    };

    for (let j = 0; j < PLUME_COUNT; j++) {
      let p = jets[j];
      if (t - p.start >= p.life) {
        p = createPlume(false);
        p.start = t;
        jets[j] = p;
      }
      const u = (t - p.start) / p.life;
      const fade = Math.sin(u * Math.PI);
      const base = p.a + 0.055 * Math.sin(p.phase + u * 4);
      const length =
        p.len * (0.38 + 0.62 * fade) * (1 - 0.77 * focusAmount + 0.3 * listenAmount) +
        amp * (0.12 + 0.31 * bands[j % 32]);

      for (let h = 0; h < PLUME_THREADS; h++) {
        const f = (h - 3.5) / 8 + 0.084 * Math.sin(17 * h + p.phase);
        const angle = base + p.width * f;
        let x = (R - 0.064) * Math.cos(angle);
        let y = (R - 0.064) * Math.sin(angle);
        const start = pos;
        add(x, y, 0, -1);

        for (let i = 0; i <= PLUME_STEPS; i++) {
          const s = i / PLUME_STEPS;
          const phase = p.phase + s * p.freq - u * 6;
          const heading =
            angle +
            s *
              (p.bend +
                0.86 * Math.sin(phase) +
                p.curl * s * (u + 0.14) +
                f * 0.54) +
            f * 0.29 * Math.cos(phase * 0.73) +
            0.17 * s * Math.sin(h * 21.1 + p.phase + s * 7 - u * 4);
          const dx = Math.cos(heading);
          const dy = Math.sin(heading);
          const stride =
            (length * (1 + 0.23 * Math.sin(h * 17 + p.phase))) / PLUME_STEPS;
          x += dx * stride;
          y += dy * stride;
          const w = (0.006 + 0.016 * (1 - s) ** 2) * (h % 3 === 0 ? 2.6 : 1);
          const e =
            Math.min(1, s * 6) *
            fade ** 1.4 *
            (1 - s ** 1.6) *
            (0.78 + 0.27 * Math.sin(phase + h)) *
            (h % 3 === 0 ? 0.36 : 1);
          add(x - dy * w, y + dx * w, e, -1);
          add(x + dy * w, y - dx * w, e, 1);
        }

        verts[start] = verts[start + 4];
        verts[start + 1] = verts[start + 5];
        add(verts[pos - 4], verts[pos - 3], 0, 1);
      }
    }

    gl.useProgram(plumeProgram);
    gl.bindVertexArray(vao);
    gl.bindBuffer(gl.ARRAY_BUFFER, mesh);
    gl.bufferData(gl.ARRAY_BUFFER, verts, gl.DYNAMIC_DRAW);
    gl.enable(gl.BLEND);
    gl.blendFunc(gl.ONE, gl.ONE);
    gl.drawArrays(gl.TRIANGLE_STRIP, 0, pos / 4);
    gl.disable(gl.BLEND);
    gl.bindVertexArray(null);
    gl.useProgram(orbProgram);
  };

  const frame = (ms: number): void => {
    if (disposed || failed || !gl || !orbProgram) {
      return;
    }

    const t = ms * 0.001;
    const rawDt = lastSec === null ? 0 : t - lastSec;
    const dt = Math.max(0, Math.min(0.08, rawDt));
    lastSec = t;

    const ease = (a: number, b: number, tau: number): number =>
      a + (b - a) * (1 - Math.exp(-dt / tau));

    const speaking = state === "speaking";
    let target = 0;
    if (speaking) {
      const intensity = speakerRms * 8;
      sustained = ease(sustained, intensity, 0.09);
      const stress = Math.max(0, Math.min(1, (sustained - 1.72) / 0.22));
      target = Math.min(1, 0.42 * intensity + 0.25 * stress * stress * (3 - 2 * stress));
    } else {
      sustained = 0;
    }

    amp = ease(amp, target, speaking ? (target > amp ? 0.09 : 0.18) : 0.087);
    for (let j = 31; j > 0; j--) {
      bands[j] = ease(bands[j], bands[j - 1], 0.012);
    }
    bands[0] = amp;

    focusAmount = ease(focusAmount, state === "thinking" ? 1 : 0, 0.15);
    listenAmount = ease(
      listenAmount,
      state === "listening"
        ? 0.58 +
            0.21 * Math.sin(t * 7.31) +
            0.13 * Math.cos(t * 3.29) +
            0.08 * Math.sin(t * 14.8)
        : 0,
      0.09,
    );
    replyAmount = ease(replyAmount, speaking ? 1 : 0, 0.1);

    if (canvas.clientWidth > 0) {
      if (currentSize <= 0) {
        resize();
      }
      gl.useProgram(orbProgram);
      gl.uniform1f(loc.t, t + offset);
      gl.uniform1f(loc.focus, focusAmount);
      gl.uniform1f(loc.listen, listenAmount);
      gl.uniform1f(loc.level, amp);
      gl.uniform1f(loc.reply, replyAmount);
      gl.uniform1fv(loc.bands, bands);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      drawWisps(t);
    }

    rafId = requestAnimationFrame(frame);
  };

  resize();
  resizeObserver = new ResizeObserver(() => {
    resize();
  });
  resizeObserver.observe(canvas);
  rafId = requestAnimationFrame(frame);

  return {
    setState(next: VoiceState): void {
      state = next;
      if (next !== "speaking") {
        speakerRms = 0;
      }
    },
    setSpeakerRms(rms: number): void {
      if (state !== "speaking") {
        speakerRms = 0;
        return;
      }
      speakerRms = sanitizeRms(rms);
    },
    dispose: noopDispose,
  };
}
