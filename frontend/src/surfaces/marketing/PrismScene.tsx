import { useEffect, useMemo, useRef } from "react";
import { Canvas, useFrame, useThree } from "@react-three/fiber";
import { Environment, Lightformer, MeshTransmissionMaterial } from "@react-three/drei";
import * as THREE from "three";

/** The rays leaving the prism: the angle each fans out at, and its colour. */
const RAYS = [
  { angle: 0.3, color: "#38bdf8" },
  { angle: 0.16, color: "#22d3ee" },
  { angle: 0.02, color: "#2dd4bf" },
  { angle: -0.12, color: "#6ee7b7" },
  { angle: -0.26, color: "#bef264" },
];
const BACKDROP = { dark: "#0a1213", light: "#e3f0ee" };
const BEAM_LENGTH = 16;
const SIDE = 2.3;
const CHAMFER = 0.2;
// The slab stands on a corner, so the beam meets it half a diagonal left of centre.
const CORNER = SIDE / Math.SQRT2;

// A ray's plane starts at the prism and runs along +x, so turning its mesh swings the ray about the prism.
const beamVertex = /* glsl */ `
  varying vec2 vUv;
  void main() {
    vUv = uv;
    gl_Position = projectionMatrix * modelViewMatrix * vec4(position.x + 0.5, position.yz, 1.0);
  }
`;

// A ray: a hot core inside a soft glow, with pulses of light travelling along it. x runs away from the prism.
const beamFragment = /* glsl */ `
  uniform vec3 uColor;
  uniform float uTime;
  uniform float uPhase;
  uniform float uInbound;
  uniform float uLight;
  varying vec2 vUv;

  void main() {
    float u = vUv.x;
    float spread = mix(mix(0.22, 1.0, u), 0.26, uInbound);
    float d = (vUv.y - 0.5) * 2.0 / spread;
    float core = exp(-d * d * 90.0);
    float glow = exp(-d * d * 5.0) * smoothstep(1.0, 0.6, abs(vUv.y - 0.5) * 2.0);
    float fade = mix(pow(1.0 - u, 1.7), smoothstep(1.0, 0.75, u), uInbound);
    float travel = fract(u * 3.2 + mix(-1.0, 1.0, uInbound) * uTime * 0.32 + uPhase);
    float pulse = exp(-pow((travel - 0.5) * 7.0, 2.0));
    float strength = (core * (0.7 + pulse) + glow * (0.09 + pulse * 0.12)) * fade;

    vec3 lit = uColor * strength + vec3(1.0) * core * fade * (0.3 + pulse * 0.6);
    vec4 onDark = vec4(lit, 1.0);
    vec4 onLight = vec4(uColor * 0.42, min(strength * 1.15, 1.0));
    gl_FragColor = mix(onDark, onLight, uLight);
    #include <colorspace_fragment>
  }
`;

type Shared = { time: { value: number }; light: boolean };

function Beam({ color, phase, inbound = false, shared, meshRef }: {
  color: string;
  phase: number;
  inbound?: boolean;
  shared: Shared;
  meshRef: (mesh: THREE.Mesh | null) => void;
}) {
  const uniforms = useMemo(() => ({
    uColor: { value: new THREE.Color(color) },
    uTime: shared.time,
    uPhase: { value: phase },
    uInbound: { value: inbound ? 1 : 0 },
    uLight: { value: 0 },
  }), [color, phase, inbound, shared.time]);

  return (
    <mesh ref={meshRef} position-x={-CORNER} scale={[BEAM_LENGTH, inbound ? 0.5 : 0.7, 1]} rotation-z={inbound ? Math.PI : 0}>
      <planeGeometry args={[1, 1]} />
      <shaderMaterial
        uniforms={uniforms}
        uniforms-uLight-value={shared.light ? 1 : 0}
        vertexShader={beamVertex}
        fragmentShader={beamFragment}
        blending={shared.light ? THREE.NormalBlending : THREE.AdditiveBlending}
        transparent
        depthTest={false}
        depthWrite={false}
      />
    </mesh>
  );
}

// A square slab of glass with wide chamfered edges, stood on one corner.
function prismGeometry() {
  const half = SIDE / 2 - CHAMFER;
  const outline = new THREE.Shape([[-half, -half], [half, -half], [half, half], [-half, half]].map(([x, y]) => new THREE.Vector2(x, y)));
  return new THREE.ExtrudeGeometry(outline, { depth: 0.22, bevelSize: CHAMFER, bevelThickness: 0.16, bevelSegments: 1 })
    .center()
    .rotateZ(Math.PI / 4);
}

function Prism({ light }: { light: boolean }) {
  const geometry = useMemo(prismGeometry, []);
  const edges = useMemo(() => new THREE.EdgesGeometry(geometry, 20), [geometry]);
  useEffect(() => () => { geometry.dispose(); edges.dispose(); }, [geometry, edges]);

  return (
    <mesh geometry={geometry} renderOrder={1}>
      {/* A hairline on every chamfer edge keeps the slab readable when no studio light is reflecting in it. */}
      <lineSegments geometry={edges} renderOrder={2}>
        <lineBasicMaterial
          color={light ? "#0f766e" : "#b6fff0"}
          opacity={light ? 0.45 : 0.3}
          blending={light ? THREE.NormalBlending : THREE.AdditiveBlending}
          transparent
          depthWrite={false}
        />
      </lineSegments>
      {/* Real transmission: the rays inside the glass bend with it and split into colour at its chamfers. */}
      <MeshTransmissionMaterial
        samples={8}
        backside
        backsideThickness={0.2}
        thickness={0.5}
        ior={1.5}
        chromaticAberration={0.05}
        anisotropicBlur={0}
        roughness={0}
        clearcoat={1}
        clearcoatRoughness={0}
        envMapIntensity={light ? 1.2 : 1.8}
        color={light ? "#f2fffc" : "#eafffb"}
        attenuationColor="#2dd4bf"
        attenuationDistance={light ? 3 : 6}
      />
    </mesh>
  );
}

function Scene({ light, running }: { light: boolean; running: boolean }) {
  const width = useThree((state) => state.viewport.width);
  const x = Math.max(width * 0.17, 0.4);
  const time = useMemo(() => ({ value: 0 }), []);
  const shared = { time, light };
  const tilt = useRef<THREE.Group>(null);
  const inbound = useRef<THREE.Mesh | null>(null);
  const rays = useRef<(THREE.Mesh | null)[]>([]);
  const pointer = useRef({ x: 0, y: 0, targetX: 0, targetY: 0 });

  useEffect(() => {
    if (!running) return;
    const follow = (event: PointerEvent) => {
      pointer.current.targetX = (event.clientX / window.innerWidth) * 2 - 1;
      pointer.current.targetY = 1 - (event.clientY / window.innerHeight) * 2;
    };
    window.addEventListener("pointermove", follow, { passive: true });
    return () => window.removeEventListener("pointermove", follow);
  }, [running]);

  useFrame((_, delta) => {
    const step = Math.min(delta, 0.1);
    const p = pointer.current;
    const ease = 1 - Math.exp(-step * 4);
    p.x += (p.targetX - p.x) * ease;
    p.y += (p.targetY - p.y) * ease;
    time.value += step;

    // The slab sways on its own and leans toward the pointer.
    tilt.current?.rotation.set(-p.y * 0.22 + Math.sin(time.value * 0.5) * 0.04, p.x * 0.3 + Math.sin(time.value * 0.33) * 0.16, 0);
    // The pointer turns the prism, so the fan of rays opens, closes and swings with it.
    rays.current.forEach((ray, index) => {
      if (ray) ray.rotation.z = RAYS[index].angle * (1 + p.x * 0.35) + p.y * 0.1;
    });
    if (inbound.current) inbound.current.rotation.z = Math.PI - p.y * 0.05;
  });

  return (
    <>
      <color attach="background" args={[light ? BACKDROP.light : BACKDROP.dark]} />
      {/* The studio the glass reflects: baked once, never fetched. */}
      <Environment resolution={128} frames={1}>
        <Lightformer form="rect" intensity={light ? 3 : 2} position={[0, 6, 1]} rotation-x={Math.PI / 2} scale={[8, 1.5, 1]} />
        <Lightformer form="rect" intensity={2.5} position={[-6, 0, 2]} rotation-y={Math.PI / 2} scale={[1.4, 6, 1]} />
        <Lightformer form="rect" intensity={1.8} color="#2dd4bf" position={[6, 0, 2]} rotation-y={-Math.PI / 2} scale={[1.4, 6, 1]} />
        <Lightformer form="rect" intensity={0.35} color="#99f6e4" position={[0, 0, 9]} scale={[14, 10, 1]} />
        {/* Two panels behind the camera: the faces turned toward the viewer sweep through them as the bar spins. */}
        <Lightformer form="rect" intensity={light ? 1.6 : 1.3} position={[-4, 2.5, 8]} rotation-y={Math.PI} scale={[2.2, 6, 1]} />
        <Lightformer form="rect" intensity={1.1} color="#5eead4" position={[4.5, -2, 8]} rotation-y={Math.PI} scale={[1.6, 5, 1]} />
      </Environment>
      <group position-x={x}>
        <Beam color="#e6fffa" phase={0.4} inbound shared={shared} meshRef={(mesh) => { inbound.current = mesh; }} />
        {RAYS.map((ray, index) => (
          <Beam key={ray.color} color={ray.color} phase={index * 0.23} shared={shared} meshRef={(mesh) => { rays.current[index] = mesh; }} />
        ))}
        <group ref={tilt}>
          <Prism light={light} />
        </group>
      </group>
    </>
  );
}

/** The hero's art: a glass prism that splits one beam into five and leans toward the pointer. Still when `running` is false. */
export default function PrismScene({ light, running }: { light: boolean; running: boolean }) {
  return (
    <Canvas
      flat
      dpr={[1, 2]}
      frameloop={running ? "always" : "demand"}
      camera={{ position: [0, 0, 10], fov: 30 }}
      role="img"
      aria-label="A glass prism splits one beam of light into five coloured rays."
    >
      <Scene light={light} running={running} />
    </Canvas>
  );
}
