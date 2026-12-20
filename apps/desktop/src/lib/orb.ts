import type { VoiceState } from "./types";

const MAX_CANVAS_PX = 1050;
const PLUME_COUNT = 84;
const PLUME_STEPS = 36;
const PLUME_THREADS = 8;

const FULLSCREEN_VERT_SRC = `#version 300 es
void main(){gl_Position=vec4(float((gl_VertexID<<1)&2)*2.-1.,float(gl_VertexID&2)*2.-1.,0.,1.);}`;

const ORB_FRAG_SRC = `#version 300 es
precision highp float;
out vec4 color;
uniform vec4 spark;
uniform float t,size,focus,listen,level,reply,S,gain;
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
 vec2 uv=(gl_FragCoord.xy/size-.5)*4.05/S;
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
 float rho=r/R;
 float pore=0.,cloud=0.;
 if(rho<1.85){
  vec2 xy=uv/R;
  vec2 drift=vec2(.124,-.106)*t;
  vec2 current=vec2(fb(xy*2.1+drift),fb(xy*2.4-drift.yx+8.))-.49;
  vec2 eddy=xy+current*.92;
  vec2 w=eddy*3.+vec2(-.12,.13)*t;
  cloud=fb(w);
  pore=fb(eddy*5.1+.95*vec2(cloud,-cloud)-drift);
 }

 if(rho<1.83){
  vec3 normal=vec3(uv/R,sqrt(max(0.,1.-r*r/(1.32*R*R))));
  float rot=.23*sin(.15*t);
  vec2 p=vec2(normal.x*cos(rot)+normal.z*sin(rot),normal.y)*3.7;
  p.x+=.35*(normal.z*cos(rot)-normal.x*sin(rot));
  vec2 flow=vec2(fb(p+.11*t),fb(p+17.-.08*t));
  vec2 q=p+1.14*flow+.009*focus*sin(19.*p.yx+t*13.);
  float cells=fb(q*1.8-t*.085);
  float fine=fb(q*17.+flow*9.);
  vec2 c=uv/R;
  float spin=.82*cloud+.57*(1.-rho)+.18*sin(.56*t);
  c=mat2(cos(spin),sin(spin),-sin(spin),cos(spin))*c;
  vec2 vv=c*2.3+vec2(t*.088,-t*.068);
  vec2 g=vec2(fb(vv+14.),fb(vv.yx+.08*t));
  float fold=fb(vv+g*1.95);
  float seam=fb(vv*2.+3.*fold+g);
  float layers=abs(seam-.52);
  float ribbon=exp(-22.*layers);
  float lava=smoothstep(.29,.68,fold+.32*(cloud-.5));
  float silk=.96*ribbon+.38*exp(-abs(layers-.086)*63.);
  float core=.14+.55*fold+.4*ribbon+.25*(fine-.5)+.26*smoothstep(.51,.72,seam)+.1*focus;
  float field=rho+.52*(.48-fold)+.37*(.47-pore)+.29*(.48-cloud);
  float falloff=(1.-smoothstep(.51,1.36,field))*(1.-smoothstep(1.32,1.78,rho));
  float filaments=.57*ribbon+.43*exp(-abs(layers-.09)*55.);
  vec2 sq=uv/R-spark.xy+.17*(g-.5)+.08*(vec2(pore,cloud)-.5);
  float flash=spark.w*(1.-smoothstep(.0,spark.z,length(sq)));
  float ember=smoothstep(.6,.82,fold*.62+.38*seam);
  vec3 dim=vec3(.19,.032,.006)*(.33+.74*lava+.82*filaments+.3*fine);
  dim+=vec3(.83,.18,.017)*(filaments*.86+lava*.16)*(.22+.78*lava);
  dim+=fire(core)*(.32*ember+.95*flash);
  dim+=vec3(.93,.40,.045)*flash*(.58+silk);
  col=dim*falloff*(.71+.46*pore+.17*focus+.14*level);
 }
 if(y<1.65){
  float inward=max(0.,-d/R);
  float depth=smoothstep(.0,.58,inward);
  float twist=depth*.85*(cloud-.46)+inward*(.34+.18*sin(t*.33+dir.y*4.));
  dir=mat2(cos(twist),sin(twist),-sin(twist),cos(twist))*dir;
  float off=(.47-cloud)*.43+(.51-pore)*.27;
  float dy=d+jitter+off*R;
  float z=(dy+sqrt(dy*dy+.020))*.5/clamp(h,.095,.68)+min(0.,dy)*1.28;
  vec2 wind=dir*(5.+z*.45)-t*.32;
  float bend=(n(wind)-.5)*z*.54+.075*z*(fb(dir*8.+z*.94-t*.36)-.5);
  vec2 strand=dir+vec2(-dir.y,dir.x)*bend;
  vec2 field=strand*16.-dir*z*2.+vec2(t*.71,t*.47);
  float curls=fb(field+fb(field*.54+t*.4)*3.);
  float strands=fb(strand*64.+curls*5.-dir*z*4.+t*.8);
  float veil=1.-smoothstep(.0,.085,abs(strands-.53));
  float f=(curls*.73+strands*.41)-.23-max(z,0.)*.51;
  float thin=(.09+.91*veil)*smoothstep(.22,.74,curls)*(1.-smoothstep(.13,1.24,z));
  float zones=smoothstep(.29,.73,pore*.68+cloud*.32);
  float blend=(.035+.60*zones)*smoothstep(.16,.96,rho+.46*(cloud-.5))*(1.-smoothstep(.87,1.55,y));
  col+=vec3(1.,.23,.02)*thin*.70*blend;
  col+=.48*fire(max(0.,f)*2.18)*blend*(1.-smoothstep(.74,.94,d));
 }
 if(d>.03 && d<.8){
  for(int i=0;i<36;i++){
   float id=float(i),age=fract(t*(.22+.15*hash(vec2(id,2)))+hash(vec2(id,3)));
   float angle=id*2.4+age*.19+floor(t*(.22+.15*hash(vec2(id,2)))+hash(vec2(id,3)))*5.;
   vec2 e=vec2(cos(angle),sin(angle))*(1.+age*.63);
   col+=vec3(1.5,.45,.04)*(1.-smoothstep(0.,.008,length(uv-e)))*sin(age*3.14159)*(1.-focus);
  }
 }
 color=vec4(col*gain,1.);
}`;

const PLUME_VERT_SRC = `#version 300 es
layout(location=0) in vec4 point;
out vec2 energy;
uniform float S;
void main(){gl_Position=vec4(point.xy*S/2.025,0.,1.);energy=point.zw;}`;

const PLUME_FRAG_SRC = `#version 300 es
precision highp float;
in vec2 energy;
out vec4 c;
uniform float gain;
void main(){float f=energy.x*pow(max(0.,1.-abs(energy.y)),2.);c=vec4(vec3(1.,.225,.019)*f*gain,0.);}`;

const PALETTE_VERT_SRC = `#version 300 es
out vec2 coord;
void main(){coord=vec2(float((gl_VertexID<<1)&2),float(gl_VertexID&2));gl_Position=vec4(coord*2.-1.,0.,1.);}`;

const PALETTE_FRAG_SRC = `#version 300 es
precision highp float;
in vec2 coord;
uniform sampler2D source;
uniform int hue;
out vec4 outColor;
void main(){
 vec3 v=texture(source,coord).rgb;
 float r=v.r,g=v.g,b=v.b;
 vec3 c=v;
 float hot=smoothstep(.12,.82,r*.4+g*.91);
 if(hue==4)c=mix(vec3(.64*r,.05*r,r),vec3(r+.25*g,.12*r+.31*g,.31*r+.52*g),hot);
 if(hue==5)c=mix(vec3(.16*r,.17*r,.95*r),vec3(.10*r+.39*g,.79*r+.41*g,.93*r+.45*g),hot);
 if(hue==6)c=mix(vec3(.02*r,.62*r,.42*r),vec3(.82*r+.48*g,.75*r+.52*g,.09*r+.3*g),hot);
 if(hue==7)c=mix(vec3(.84*r,.075*r,.014*r),vec3(1.14*r,.44*r+.7*g,.09*r+.39*g),hot);
 outColor=vec4(c,1.);
}`;

export type FlameColor = "indigo" | "violet" | "jade" | "ember";

const FLAME_HUES: Record<FlameColor, number> = {
  indigo: 5,
  violet: 4,
  jade: 6,
  ember: 7,
};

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
  spark: WebGLUniformLocation | null;
  scale: WebGLUniformLocation | null;
  gain: WebGLUniformLocation | null;
}

/** Look of the orb while Talk is starting, relative to the listening look. */
const STARTING_LOOK = { S: 0.42, gain: 0.85, rate: 2.5, wisp: 0.45 } as const;
const READY_GROW_MS = 900;
const FAILURE_FADE_MS = 400;
const FAILURE_SHRINK = 0.6;

interface OrbLook {
  S: number;
  gain: number;
  rate: number;
  wisp: number;
}

const easeOutCubic = (u: number): number => 1 - (1 - u) ** 3;

export interface SolarOrbHandle {
  setState(next: VoiceState): void;
  setSpeakerRms(rms: number): void;
  /** Shrinks to 0.4x and fades to black over 400 ms, then calls `onDone` once. */
  playFailure(onDone: () => void): void;
  dispose(): void;
}

export interface SolarOrbOptions {
  canvas: HTMLCanvasElement;
  initialState: VoiceState;
  initialSpeakerRms: number;
  flameColor: FlameColor;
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
  let paletteProgram: WebGLProgram | null = null;
  let offscreenTex: WebGLTexture | null = null;
  let offscreenFbo: WebGLFramebuffer | null = null;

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
      if (paletteProgram) {
        gl.deleteProgram(paletteProgram);
        paletteProgram = null;
      }
      if (offscreenFbo) {
        gl.deleteFramebuffer(offscreenFbo);
        offscreenFbo = null;
      }
      if (offscreenTex) {
        gl.deleteTexture(offscreenTex);
        offscreenTex = null;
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
      playFailure: (onDone) => onDone(),
      dispose: noopDispose,
    };
  }

  const orbBuild = createProgram(gl, FULLSCREEN_VERT_SRC, ORB_FRAG_SRC, "orb");
  if (!orbBuild.program) {
    fail(orbBuild.error ?? "Failed to initialize orb shader program.");
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      playFailure: (onDone) => onDone(),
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
      playFailure: (onDone) => onDone(),
      dispose: noopDispose,
    };
  }
  plumeProgram = plumeBuild.program;
  shadersToDelete.push(...plumeBuild.shaders);

  const paletteBuild = createProgram(
    gl,
    PALETTE_VERT_SRC,
    PALETTE_FRAG_SRC,
    "palette",
  );
  if (!paletteBuild.program) {
    fail(paletteBuild.error ?? "Failed to initialize palette shader program.");
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      playFailure: (onDone) => onDone(),
      dispose: noopDispose,
    };
  }
  paletteProgram = paletteBuild.program;
  shadersToDelete.push(...paletteBuild.shaders);
  const paletteSource = gl.getUniformLocation(paletteProgram, "source");
  const paletteHue = gl.getUniformLocation(paletteProgram, "hue");
  const hueValue = FLAME_HUES[options.flameColor] ?? FLAME_HUES.indigo;

  offscreenTex = gl.createTexture();
  offscreenFbo = gl.createFramebuffer();
  if (!offscreenTex || !offscreenFbo) {
    fail("Failed to allocate the offscreen framebuffer.");
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      playFailure: (onDone) => onDone(),
      dispose: noopDispose,
    };
  }

  const loc: OrbUniformLocations = {
    size: gl.getUniformLocation(orbProgram, "size"),
    t: gl.getUniformLocation(orbProgram, "t"),
    focus: gl.getUniformLocation(orbProgram, "focus"),
    listen: gl.getUniformLocation(orbProgram, "listen"),
    level: gl.getUniformLocation(orbProgram, "level"),
    reply: gl.getUniformLocation(orbProgram, "reply"),
    bands: gl.getUniformLocation(orbProgram, "bands"),
    spark: gl.getUniformLocation(orbProgram, "spark"),
    scale: gl.getUniformLocation(orbProgram, "S"),
    gain: gl.getUniformLocation(orbProgram, "gain"),
  };
  const plumeScale = gl.getUniformLocation(plumeProgram, "S");
  const plumeGain = gl.getUniformLocation(plumeProgram, "gain");

  vao = gl.createVertexArray();
  mesh = gl.createBuffer();
  if (!vao || !mesh) {
    fail("Failed to allocate WebGL 2 geometry buffers.");
    return {
      setState: () => {},
      setSpeakerRms: () => {},
      playFailure: (onDone) => onDone(),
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
  let nextBurst = 0.52;
  let burst: {
    t: number;
    life: number;
    x: number;
    y: number;
    width: number;
    angle: number;
  } | null = null;
  let origin: number | null = null;

  let focusAmount = 0;
  let listenAmount = 0;
  let amp = 0;
  let sustained = 0;
  let replyAmount = 0;
  let lastSec: number | null = null;
  let currentSize = 0;

  const look: OrbLook =
    state === "starting" ? { ...STARTING_LOOK } : { S: 1, gain: 1, rate: 1, wisp: 1 };
  // Motion clock integrated as dt x rate so a rate change never jumps time.
  let clock = 0;
  let lastMs: number | null = null;
  let growPending = false;
  let grow: { from: OrbLook; startMs: number } | null = null;
  let failurePending: (() => void) | null = null;
  let failure: { from: OrbLook; startMs: number; onDone: () => void } | null = null;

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
    gl.bindTexture(gl.TEXTURE_2D, offscreenTex);
    gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, s, s, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.CLAMP_TO_EDGE);
    gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
    gl.bindFramebuffer(gl.FRAMEBUFFER, offscreenFbo);
    gl.framebufferTexture2D(
      gl.FRAMEBUFFER,
      gl.COLOR_ATTACHMENT0,
      gl.TEXTURE_2D,
      offscreenTex,
      0,
    );
    if (gl.checkFramebufferStatus(gl.FRAMEBUFFER) !== gl.FRAMEBUFFER_COMPLETE) {
      gl.bindFramebuffer(gl.FRAMEBUFFER, null);
      fail("The offscreen framebuffer is incomplete.");
      return;
    }
    gl.bindFramebuffer(gl.FRAMEBUFFER, null);
    gl.useProgram(orbProgram);
    gl.uniform1f(loc.size, s);
  };

  const sparks = (time: number): void => {
    if (!gl) {
      return;
    }
    if (time >= nextBurst) {
      const a = Math.random() * 2 * Math.PI;
      const r = 0.65 * Math.sqrt(Math.random());
      const life = 1.65 + 1.65 * Math.random();
      burst = {
        t: time,
        life,
        x: r * Math.cos(a),
        y: r * Math.sin(a),
        width: 0.22 + 0.135 * Math.random(),
        angle: a + Math.PI * 0.5,
      };
      nextBurst = time + life + 0.75 - 1.5 * Math.log(1 - Math.random());
    }
    if (!burst) {
      gl.uniform4f(loc.spark, 0, 0, 0.3, 0);
      return;
    }
    const u = Math.min(1, (time - burst.t) / burst.life);
    const g = Math.sin(Math.PI * Math.pow(u, 0.78)) ** 2;
    gl.uniform4f(
      loc.spark,
      burst.x + 0.18 * u * Math.cos(burst.angle),
      burst.y + 0.18 * u * Math.sin(burst.angle),
      burst.width * (0.67 + 0.5 * u),
      g,
    );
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
      const reach = R * (0.87 - 0.99 * Math.sqrt(p.phase / 6.28));
      const length =
        look.wisp *
        (p.len * (0.38 + 0.62 * fade) * (1 - 0.77 * focusAmount + 0.3 * listenAmount) +
          amp * (0.12 + 0.31 * bands[j % 32]));

      for (let h = 0; h < PLUME_THREADS; h++) {
        const f = (h - 3.5) / 8 + 0.084 * Math.sin(17 * h + p.phase);
        const angle = base + p.width * f;
        let x = (R - 0.064 - reach) * Math.cos(angle);
        let y = (R - 0.064 - reach) * Math.sin(angle);
        const start = pos;
        add(x, y, 0, -1);

        for (let i = 0; i <= PLUME_STEPS; i++) {
          const s = i / PLUME_STEPS;
          const phase = p.phase + s * p.freq - u * 6;
          const heading =
            angle +
            0.77 * (1 - s) * Math.sin(p.phase + u * 2) +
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
            ((length + reach * 0.72) * (1 + 0.23 * Math.sin(h * 17 + p.phase))) / PLUME_STEPS;
          x += dx * stride;
          y += dy * stride;
          const w = (0.006 + 0.016 * (1 - s) ** 2) * (h % 3 === 0 ? 2.6 : 1);
          const e =
            0.52 *
            Math.min(1, s * 3) *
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
    gl.uniform1f(plumeScale, look.S);
    gl.uniform1f(plumeGain, look.gain);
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

    const wallDt = lastMs === null ? 0 : Math.max(0, ms - lastMs) * 0.001;
    lastMs = ms;
    if (growPending) {
      growPending = false;
      grow = { from: { ...look }, startMs: ms };
    }
    if (grow) {
      const u = Math.min(1, (ms - grow.startMs) / READY_GROW_MS);
      const e = easeOutCubic(u);
      look.S = grow.from.S + (1 - grow.from.S) * e;
      look.gain = grow.from.gain + (1 - grow.from.gain) * e;
      look.rate = grow.from.rate + (1 - grow.from.rate) * e;
      look.wisp = grow.from.wisp + (1 - grow.from.wisp) * e;
      if (u >= 1) {
        grow = null;
      }
    }
    if (failurePending) {
      failure = { from: { ...look }, startMs: ms, onDone: failurePending };
      failurePending = null;
      grow = null;
    }
    let failureDone: (() => void) | null = null;
    if (failure) {
      const u = Math.min(1, (ms - failure.startMs) / FAILURE_FADE_MS);
      const e = u * u;
      look.S = failure.from.S * (1 - FAILURE_SHRINK * e);
      look.gain = failure.from.gain * (1 - e);
      if (u >= 1) {
        failureDone = failure.onDone;
        failure = null;
      }
    }
    clock += wallDt * look.rate;
    const t = clock;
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
      gl.uniform1f(loc.scale, look.S);
      gl.uniform1f(loc.gain, look.gain);
      gl.uniform1f(loc.focus, focusAmount);
      gl.uniform1f(loc.listen, listenAmount);
      gl.uniform1f(loc.level, amp);
      gl.uniform1f(loc.reply, replyAmount);
      gl.uniform1fv(loc.bands, bands);
      origin ??= t;
      sparks(t - origin);
      gl.bindFramebuffer(gl.FRAMEBUFFER, offscreenFbo);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
      drawWisps(t);
      gl.bindFramebuffer(gl.FRAMEBUFFER, null);
      gl.clearColor(0, 0, 0, 1);
      gl.clear(gl.COLOR_BUFFER_BIT);
      gl.useProgram(paletteProgram);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, offscreenTex);
      gl.uniform1i(paletteSource, 0);
      gl.uniform1i(paletteHue, hueValue);
      gl.drawArrays(gl.TRIANGLES, 0, 3);
    }

    rafId = requestAnimationFrame(frame);
    failureDone?.();
  };

  resize();
  resizeObserver = new ResizeObserver(() => {
    resize();
  });
  resizeObserver.observe(canvas);
  rafId = requestAnimationFrame(frame);

  return {
    setState(next: VoiceState): void {
      if (state === "starting" && next !== "starting") {
        growPending = true;
      }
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
    playFailure(onDone: () => void): void {
      failurePending = onDone;
    },
    dispose: noopDispose,
  };
}
