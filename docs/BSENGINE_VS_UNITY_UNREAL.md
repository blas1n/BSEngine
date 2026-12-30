# BSEngine vs Unity/Unreal 비교 보고서

> ## ⚠️ 먼저 읽을 것 — 이 문서는 구조적으로 낡는다
>
> 아래 본문은 **날짜가 붙은 스냅샷이 쌓인 것**이다. 병합은 계속되므로 오래된 절의 "없음"은
> 대부분 이미 거짓이다. **실제로 이 문서의 산문을 근거로 항목을 분류했다가 네 번 틀렸다**
> (CSM, 스크립팅 타입 안전성, 플랫폼 폭, 그리고 데칼/RPC/천/IK가 한꺼번에).
>
> **다음 작업을 고를 때는 이 문서가 아니라 `grep`으로 부재를 확인할 것.** 확인 비용은 명령
> 한 줄이고, 틀렸을 때 비용은 이미 있는 기능을 다시 만드는 것이다.

---

## 상용 엔진 표준 기능 대비 격차 (2026-09-29 셀프 리뷰, 전부 grep으로 부재 확인함)

master `e3b5c728` 기준. 아래 "현재 남은 작업" 표는 2026-09-28에 비었지만, **그 표는 작업하다 드러난 격차만 모은
것이라 상용 엔진과의 격차 목록이 아니었다.** 이번에는 Unity·Unreal·Godot이 모두 기본 제공하는 기능 목록을 먼저
세우고 코드에서 하나씩 grep했다. 확인 명령은 전부 `crates/`의 `.rs`·`.wgsl`을 대상으로 하고 대소문자를 무시한다
(`grep -rliE "<패턴>" crates --include=*.rs --include=*.wgsl`).

⚠️ **함정 기록:** 첫 검사는 `grep -E "(?i)..."`로 했다가 모든 패턴이 0을 냈다 — `grep -E`는 `(?i)`를 모르므로 존재하는
천 솔버마저 "없음"으로 나왔다. 존재하는 것 하나를 먼저 같은 방식으로 찾아 **정상성 검사**를 하고 나서 0을 믿을 것.

⚠️ **"예전에 있었다"의 정체:** DOF·모션 블러·컬러 그레이딩·캐릭터 컨트롤러·반사 프로브·입력 맵은 git 이력에 `feat:
<이름> component`로 추가된 적이 있다. 전부 렌더/물리 구현 없이 필드만 있던 **zoo 컴포넌트**였고 `8a623ca7`(#1705)·
`00a86d12`에서 삭제됐다. 이력 검색(`git log -S`)으로 "있었다"고 판단하지 말 것.

### 코드에 없는 것

| 영역 | 항목 | 패턴 → 결과 | 세 엔진 |
|---|---|---|---|
| 게임플레이 | ~~**캐릭터 컨트롤러**~~ → **키네마틱** 캐릭터 컨트롤러, 닫힘 | ⚠️ 이 행의 원래 판정(`character_?controller\|move_and_slide` → 0)은 틀렸다: 동적 강체용 `CharacterBody`(item 27, 회전 잠금 + 착지 레이)가 이미 있었고 이름이 달라 grep이 놓쳤다. 없던 것은 세 엔진의 주력인 키네마틱 스윕·슬라이드 방식 → 2026-09-29 `CharacterController`(Rapier KCC: 벽 슬라이드·경사 한계·계단 오르기·바닥 붙기, `Bsengine.moveCharacter`·`isCharacterGrounded`)로 닫힘. 확인: `grep -n "pub struct CharacterController" crates/bsengine-physics/src/components.rs` | Unity `CharacterController`, Unreal `CharacterMovementComponent`, Godot `CharacterBody3D.move_and_slide` |
| 게임플레이 | ~~**입력 액션 맵·리바인딩**~~ 닫힘 | `InputAction\|action_?map\|rebind` → 0(판정 맞음; `catalog --concept` input/action/binding/key/axis로도 재확인) → 2026-09-29 `project.toml`의 `[input.actions]` + `InputActions`/`ActionState`(bsengine-input) + `isActionPressed/Down/Up`·`getActionStrength`·`getAxis`·`getVector`·`get/setActionBindings`로 닫힘. 키·마우스·게임패드 버튼·스틱 방향·트리거 바인딩, 데드존 재정규화(Godot식), 잘못된 바인딩은 시작·패키징에서 실패. ~~매핑 컨텍스트·홀드/탭 인터랙션은 없음~~ → 2026-10-27 닫힘: `[input.contexts.<이름>]`(priority·enabled, 상위 컨텍스트가 매핑한 입력을 하위에서 소비 — Unreal Mapping Context, 같은 priority는 Unity Action Map)과 매핑별 `interaction = "hold" | "tap" | "hold_and_release"`(`isActionTriggered`·`isActionOngoing`·`isActionCanceled`·`getActionHoldTime`, `enableInputContext`·`disableInputContext`). 확인: `grep -n "pub struct InputContext\|pub enum Interaction" crates/bsengine-input/src/*.rs`. 같은 작업에서 스크립트가 키 11개만 읽던 결함과 `onKeyDown`이 #1829 이후 한 번도 안 불리던 결함을 찾아 #1916으로 고침. 확인: `grep -n "pub struct InputActions" crates/bsengine-input/src/actions.rs` | Unity Input System, Unreal Enhanced Input, Godot `InputMap` |
| 애니메이션 | ~~루트 모션~~ 닫힘 | `root_?motion` → 0 → 2026-09-30 `RootMotion`(bone 이름, 빈 값=스킨 첫 조인트): 루트 본의 **수평 이동**을 모델 공간에서(아마추어 회전·스케일 통과) 재서 포즈에서 빼고 엔티티 `Transform`에 적용, 수직은 포즈에 남김(Unity "Bake Y into pose" 기본), 루프 랩·역재생·첫 프레임 포함. `apply_to_transform=false`면 `last_delta`만 보고(스크립트가 `moveCharacter`로). 2026-09-30 **요(yaw) 추출**도: 모델 +Y 둘레 트위스트(스윙-트위스트, 기울기·롤은 포즈에 남김), 포즈에서 휴지 요로 되돌리고 엔티티를 `rotation * delta`로 회전(Unity `deltaRotation`식), 매 구간의 이동은 **그 구간 시작의 루트 방향 기준**으로 재서 호를 걷는 클립이 두 번 돌지 않음(이동만 모드와 같은 위치에 도착), 루프 랩도 방향을 이어받음. `apply_rotation=false`는 Unity "Root Transform Rotation: Bake Into Pose". `last_rotation_delta` 보고. 확인: `grep -n "fn apply_root_motion" crates/bsengine-gltf/src/skinned_mesh.rs` | 셋 다 |
| 애니메이션 | ~~애니메이션 이벤트~~ 닫힘 | `AnimationEvent\|anim_?event` → 0 → 2026-09-30 `AnimationEvents`(엔티티에 {clip, time, name} 목록; glTF엔 이벤트가 없어 클립이 아닌 엔티티에) — 재생 헤드가 지날 때 한 번(루프 랩·여러 랩·역재생 포함), `AnimationEventFired` ECS 이벤트 + 스크립트 `Bsengine.onAnimationEvent(entity, (name, clip) => …)`. 같은 작업에서 역방향 루프가 0 아래로 영영 내려가던 결함을 고침. 확인: `grep -n "pub struct AnimationEvents" crates/bsengine-core/src/animation_events.rs` | Unity Animation Event, Unreal Anim Notify, Godot 메서드 트랙 |
| 애니메이션 | ~~모프 타깃(블렌드셰이프)~~ 닫힘 | `morph_?target\|blend_?shape` → 0 → 2026-09-30 glTF 타깃(위치·노멀 델타, `extras.targetNames`, 기본 가중치, 임포트 스케일) → `MorphWeights`(core) → 스키닝 컴퓨트 안에서 **스킨 전에** 가중합(스킨 없는 메시도 항등 조인트 하나로 같은 경로). ⚠️ downlevel 한도(스테이지당 스토리지 버퍼 4개)를 스키닝이 이미 다 써서 델타는 `rest` 버퍼 뒤에, 가중치는 유니폼에(최대 64 타깃). 스크립트 `setMorphWeight/getMorphWeight/getMorphTargetNames`. 2026-09-30 클립의 `weights` 트랙도 재생: `KeyframeValues::Weights` → 메시를 그리는 노드(`MeshData.node`)로 `animate_morph_weights`가 샘플(스켈레톤 없는 모프 메시도 클립 라이브러리+플레이어를 받음). 새 셋 `AnimationPoseSystems`(루트 모션·가중치)가 `AnimationSystems` 뒤, 스크립트는 그 뒤 -- Unity `LateUpdate`처럼 스크립트가 설정한 가중치가 클립을 이김. CubicSpline은 값 블록만(탄젠트 무시, 이동 샘플러와 같은 단순화). 첫 메시만(스키닝과 같은 제약). 확인: `grep -n "pub struct MorphWeights" crates/bsengine-core/src/morph_weights.rs` | 셋 다(glTF도 morph target을 담음) |
| 렌더링 | ~~**반사 프로브**~~ 닫힘 | `reflection_?probe` → 0(`catalog --concept` reflection/cubemap/specular도 0 확인) → 2026-09-30 `ReflectionProbe`(bsengine-core): 프로브 위치에서 큐브맵 1회 캡처(라이트 프로브 캡처 셰이더 재사용, 하드웨어 큐브 규약으로 Y 플립) → 하늘과 같은 `prefilter_from_cubemap` → 큐브 배열(최대 4) 슬롯, 박스 안에서 스카이 스페큘러를 **대체**, 박스 투영 선택(기본 꺼짐, Unity·Godot와 같음), 겹치면 가장 작은 박스 우선. 2026-10-20 **실시간 갱신**: `ReflectionProbe::update = Realtime`(라이트 프로브와 같은 `ProbeUpdate`; Unity Refresh Mode "Every frame"·Godot `UPDATE_ALWAYS`) — Unity "Individual faces" 시간 분할처럼 한 프레임에 한 면씩 다시 캡처하고 여섯 면이 다 새로 들어오면 그때 프리필터해 슬롯에 반영(반쯤 갱신된 큐브가 보이지 않음), 여러 실시간 프로브는 차례로. 움직이는 물체·라이트 변화가 반사에 최대 12프레임 늦게 보임(면이 캡처된 직후의 변화는 다음 갱신이 끝날 때 반영; 실시간 프로브가 n개면 차례로 돌아 12n). 2026-10-23 **블렌딩**(Unreal 캡처의 크기 정렬 + 전이 거리, Godot·Unity HDRP의 블렌드 거리 — 셋 다 박스 면에서 안쪽으로 잼): `blend_distance`(기본 1, 세 엔진의 기본값; 0은 하드 엣지)만큼 면 안쪽에서 몫이 0→1, 박스가 작은 것부터 앞의 것들이 남긴 몫을 가져가고 나머지는 하늘 스페큘러(모든 박스 밖에서만 전부). 셰이더는 로컬 배열 정렬 대신 매 회 "다음으로 큰 박스"를 고름 — FXC가 계산된 인덱스로 로컬 배열을 쓰는 루프를 못 풂(X3511, D3D12에서만 실패). ⚠️ 테스트는 톤 매핑·블룸을 끄고 선형으로 잼 — 블룸이 어두워지는 이웃 때문에 블렌드 구간에서 몫을 1/10 깎았음. 2026-10-23 **SSR 합성**(사용자 결정: 이전 프레임 SSR — HDRP 방식): SSR이 켜진 카메라면 깊이 프리패스(데칼과 공유) 뒤에 노멀 프리패스(같은 `vs_main`, LessEqual·깊이 안 씀, 노멀맵·ORM 포함, 데칼 노멀은 빠짐)가 돌고, 트레이스가 **불투명 패스 전에** 이번 프레임 깊이·노멀로 행진해 맞은 점을 지난 프레임 카메라로 재투영해 **지난 프레임 HDR**(SSGI 합성 뒤·포그 전에 복사)에서 빛을 읽음 → 메시 셰이더가 SSR→프로브→하늘 순으로, 맞은 몫만큼 환경 스페큘러를 **대체**하고 같은 `F·brdf`를 곱함(금 거울은 금색, 하늘이 두 번 반사되지 않음). 반사는 1프레임 늦음(HDRP와 같음), 첫 프레임·리사이즈 뒤엔 히스토리가 없어 환경 그대로; 지난 프레임에 화면 밖이던 히트는 없음으로. 투명(opacity<1)은 SSR을 안 읽음 — 그 픽셀의 트레이스는 뒤의 불투명면의 것. 셰이더 샘플 텍스처 16개 한도는 DBuffer 두 장을 2층 배열 하나로 합쳐(색 층은 sRGB 뷰로 쓰고 셰이더가 디코드) 비운 자리에. 릴리스 1080p(RTX 3060): +1.0~1.2 ms(프리패스 포함). ⚠️ 테스트 함정: SSR 켠 첫 프레임은 반사가 없어 "아무것도 안 더한다" 테스트가 공짜로 통과 → 두 번째 프레임을 잼; 하네스 큐브는 면마다 틴트라 금속 바닥의 F0가 틴트됨 → 흰 plane; 스치는 각에서 F·brdf가 0.38이라 "빨강의 몫 = 가중치" 가정이 틀림; 투명 판이 기둥을 가리면 히스토리의 기둥이 어두워져 반사가 판 없이도 절반 → 판은 기둥에서 비켜 놓고 전제로 단언; 회색 DBuffer가 아니면 sRGB 디코드 누락이 안 보임(0·255는 디코드해도 그대로). **지형 SSR 2026-12-01**: 지형이 메시 셰이딩(SSR 텍스처를 읽음)이 된 다음 PR에서 노멀 프리패스에도 그림 — 지형 셰이더의 같은 `surface`로 `fs_ssr_normal`(`terrain_ssr_normal_pipeline`, 그룹 2는 메시 프리패스처럼 비움, 슬롯·레이어 그룹은 불투명 패스의 `terrain_plan`·`terrain_bind_groups`). 전엔 지형 픽셀이 "표면 없음"으로 남아 매끈한 레이어도 화면 반사가 없었음; 같은 프리패스를 쓰는 레이 트레이스 반사도 함께 지형에서 출발. 테스트(`pixels_ssr.rs`): ORM 레이어로 매끈한(5/255) 지형 바닥이 빨간 기둥을 반사(전제: SSR 켜면 빨강 +4 넘게) + 같은 텍스처·러프니스의 메시 바닥과 픽셀 ±1. 커스텀 셰이더는 릿이면 2026-11-06부터 프리패스에 그려 SSR이 있고, 언릿은 반사할 표면이 없음(Unity Unlit과 같음). 2026-10-25 **움직이는 물체의 반사**: 노멀 프리패스가 속도도 써서(`fs_main`과 같은 계산) 히트를 그 속도로 지난 프레임에 재투영 — 전엔 카메라만으로 재투영해 움직인 물체의 반사가 그 물체가 떠난 바닥을 읽었음(HDRP도 프리패스 모션 벡터로 같은 일). 속도가 없는 픽셀(지형·커스텀 셰이더)은 카메라 재투영 그대로. 확인: `grep -n "pub struct ReflectionProbe" crates/bsengine-core/src/reflection_probe.rs`, `grep -n "fn reflection_probe_weight" crates/bsengine-rhi-wgpu/src/surface.rs` | Unity Reflection Probe, Unreal Sphere/Box Reflection Capture, Godot `ReflectionProbe` |
| 렌더링 | ~~**DOF**~~ 닫힘 | `depth_?of_?field\|bokeh_scale` → 1(`scripting/src/ops.rs` 삭제된 스냅샷의 주석) → 2026-09-30 `DepthOfField`(카메라): Godot·Unity Gaussian식 근·원 거리 밴드(거리+전이), 톤매핑 전 HDR에서 32탭 골든앵글 디스크 수집, 스캐터-애즈-개더 가중(선명한 피사체는 헤일로 없음, 흐린 전경은 초점 맞은 배경 위로 번짐, 뒤쪽 흐린 배경은 선명한 피사체를 넘지 않음). 물리 렌즈 모델(초점거리·조리개)·보케 모양은 없음. 확인: `grep -n "fn fs_dof" crates/bsengine-rhi-wgpu/src/post_process.rs` | 셋 다 |
| 렌더링 | ~~모션 블러~~·~~오브젝트별 모션 벡터~~ 닫힘 | `motion_?blur\|shutter_angle` → 1(같은 주석) → 2026-09-30 `MotionBlur`(core): 깊이+이전 프레임 무지터 view-proj로 재투영한 화면 속도를 따라 HDR 이미지에서 N탭 평균(피사계 심도 뒤, 블룸 앞 -- Unreal 순서). 파라미터는 Unity·Unreal 공통(강도 0.5, 화면 5% 클램프). 컷 뒤 첫 프레임은 선명(`invalidate_history`). 에디터 오빗 카메라에선 끔. 2026-10-01 **오브젝트별 모션 벡터**: 불투명 패스가 `Rg16Float` 속도 버퍼(`VELOCITY_FORMAT`)에 메시마다 자기 움직임+카메라 움직임을 uv 단위로 씀(무지터 view-proj와 이전 프레임 view-proj, 모델 유니폼의 `prev_model` -- 256B 스트라이드 안에 들어가 버퍼 증가 없음). 이전 행렬은 렌더 플러그인이 엔티티별로 기억(`Local<HashMap<Entity, Mat4>>`, 매 프레임 재구성). TAA는 속도로 히스토리를 찾고 모션 블러는 속도를 따라 번짐 -- 정지 카메라 앞에서 움직이는 물체도 번짐(Unreal·HDRP식; URP는 카메라만). 속도를 안 쓰는 표면(하늘·터레인·커스텀 셰이더·반투명)은 클리어 값 "없음"(65504) → 깊이+카메라 재투영으로 폴백; 그래서 터레인·커스텀 셰이더를 불투명 메시보다 먼저 그림(뒤에 가려진 움직이는 메시의 속도가 남지 않게). MSAA에선 노멀처럼 리졸브. **스키닝 변형 2026-11-04 포함**: 스킨드 메시마다 이전 프레임의 스킨된 정점 사본(`SkinnedBuffers::previous`)을 두고 `vs_main`이 정점 버퍼 슬롯 1의 `@location(6) prev_pos`로 이전 위치를 읽음(Unreal 스킨 캐시·Unity 스킨드 모션 벡터처럼 이전 프레임 스키닝 보관) — `flush_skinning`이 포즈된 메시는 디스패치 *전*에 복사, 포즈가 유지된 메시는 한 번 복사(애니메이션이 멈추면 번짐도 멈춤), 첫 포즈는 디스패치 *뒤*에 복사(보인 적 없는 바인드 포즈에서의 점프는 움직임이 아님). 스킨 안 된 메시는 자기 정점 버퍼를 슬롯 1에 바인드해 `prev_pos == pos` — 속도는 전과 같음(파이프라인 변형 없음, 깊이 프리패스·SSR 노멀·메시·투명 네 파이프라인에 슬롯 추가). 확인: `grep -n "VELOCITY_FORMAT" crates/bsengine-rhi-wgpu/src/post_process.rs` | Unreal·Unity(오브젝트별은 Unreal·HDRP); Godot 없음 |
| 렌더링 | ~~**컬러 그레이딩 LUT**~~ 닫힘 | `color_?grading\|colou?r_lut` → 0 → 2026-09-30 `ColorGrading`(카메라 컴포넌트): 대비·채도·컬러 필터를 톤매핑 **뒤** sRGB 디스플레이 공간에서(Godot·URP LDR 방식; Unreal·HDRP는 톤매핑 전 HDR — 갈림, LUT와 같은 공간을 택함), Unity 순서(대비→필터→채도). LUT는 `ColorGrading::lut`(스트립 N²×N, Unreal 레이아웃, 트라이리니어, `lut_contribution`)로 조정 뒤에 적용 — 스트립이 아니거나 BC 압축이면 거부하고 언바인드. 확인: `grep -n "fn apply_grading" crates/bsengine-rhi-wgpu/src/post_process.rs` | 셋 다 |
| 렌더링 | ~~TAA 외 AA~~ 닫힘 -- ~~FXAA~~·~~MSAA~~·~~SMAA~~ | `msaa\|fxaa\|smaa` → 0 → 2026-09-30 `Fxaa`(core): FXAA 3.11 품질 알고리즘(루마 대비 → 에지 방향 → 양쪽 끝까지 걷기 → 가까운 끝 기준 블렌드 + 서브픽셀 항), 톤매핑된 LDR에, TAA 리졸브 **앞**(TAA가 FXAA 결과를 누적). 세 임계값은 FXAA 3.11 기본값(0.166/0.0833/0.75). sRGB 타깃이면 루마를 sqrt로 지각 공간에. 셋 다 있는 유일한 비-TAA AA라 먼저. 2026-10-01 **MSAA**: `[render] msaa = 4`(프로젝트 설정 — Unity URP 에셋·Godot `msaa_3d`처럼 카메라별 아님) → `MsaaSettings` → 지오메트리 패스 4개(불투명·스카이·투명·파티클)가 4x 멀티샘플 HDR·노멀·깊이에 그리고 패스마다 리졸브(조건부 스킵해도 안전), WebGPU엔 깊이 리졸브가 없어 전용 풀스크린 패스(샘플 0 → `frag_depth`, URP CopyDepth식)로 `depth_view`를 채워 SSAO·포그·DOF·모션 블러·TAA·SSR이 그대로 읽음. 파이프라인 6개(메시·투명·터레인·스카이·커스텀·파티클)는 같은 디스크립터로 1x/4x 두 벌을 만들어 프레임마다 고름. 4x만(WebGPU 보장), 어댑터가 못 하면 꺼짐(경고 1회). 2026-10-01 **SMAA**: `Smaa`(core, 카메라) — 레퍼런스 `SMAA.hlsl`(Jimenez, MIT) SMAA 1x 포팅: 루마 에지(국소 대비 적응) → 블렌드 가중치(양끝 탐색·교차 에지·`AreaTex`, High/Ultra는 대각·코너) → 이웃 블렌드. `AreaTex`/`SearchTex`는 레퍼런스 헤더 바이트 그대로(`crates/bsengine-rhi-wgpu/src/smaa/*.bin`). 프리셋 Low/Medium/High/Ultra(레퍼런스 값, 기본 High — URP처럼). FXAA와 같은 자리(톤매핑 뒤 LDR, TAA 리졸브 앞), 둘 다 켜면 SMAA만(URP·Godot 모두 한 선택지). 테이블·타깃은 처음 켤 때 생성. 확인: `grep -n "fn fs_fxaa" crates/bsengine-rhi-wgpu/src/post_process.rs`, `grep -n "fn fs_weights" crates/bsengine-rhi-wgpu/src/smaa.rs` | FXAA는 셋 다; SMAA는 Unity URP·Godot(Unreal 없음); MSAA는 셋 다 |
| 렌더링 | ~~라이트맵 베이크~~ 닫힘(디렉셔널 포함) | `light_?map` → 0이었음(2026-10-15). 지금: #1969 `Vertex::uv2`(glTF `TEXCOORD_1` 또는 `lightmap_uv::unwrap` 자동 언랩; 스킨·모프 메시·터레인·천은 제외) · #1970 `Lightmap` 컴포넌트 + `LightmapAtlas`(1024²×4 RGBM 선형 8비트, 텍스처 세대가 바뀔 때만 다시 그림)로 디퓨즈 ambient/IBL/프로브 항을 **대체**(스페큘러 유지; 터레인은 샘플 텍스처 16개 한도로 라이트맵 없는 group 2 변형) · #1971 `bsengine-bake`(SAH BVH, 결정적 CPU 패스 트레이서, 라이트 공식은 메시 셰이더 그대로, E/π 단위, 패킹·딜레이션) · #1972 라이트 4종 `LightBakeMode`(Realtime / Indirect 기본 / Baked)와 `LightmapStatic`(명시적 옵트인) · #1973 `bsengine-runtime --bake <프로젝트>`(헤드리스 로드, 스크립트 정지, 메시 CPU 사본; `assets/lightmaps/<씬>/lightmap_N.png` + `srgb: false` 사이드카 + `<씬>.lightmaps`를 씬 로드가 이름으로 적용) · full 모드(`Baked` 라이트의 직접광·그림자도 굽고, 라이트맵 있는 드로우만 그 라이트를 건너뜀 — `LightUniform`·렉트 유니폼의 빈 자리에 비트마스크). 2026-10-16~18: #1975 쿡이 `<씬>.lightmaps`와 그 레이어를 걸어 pak·단일 실행 파일에 포함 · #1976 MCP `game_bake_lightmaps` + 에디터 씬 로드가 라이트맵 적용 · #1977 에디터 Bake Lightmaps 버튼(`--bake`를 스레드에서) · #1978 `GpuBaker`(같은 트레이서를 WGSL 컴퓨트로, CPU 기준과 비교 테스트) · #1979 `--backend gpu|cpu|auto`(auto는 하드웨어 GPU가 있으면 GPU). 2026-10-21 디렉셔널 라이트맵(아래 PBR 텍스처 맵 행 ④). **없음**: `Baked` 라이트 아래 움직이는 물체가 라이트맵 표면에 드리우는 그림자(셋 다 같은 한계). 확인: `grep -n "fn run_bake" crates/bsengine-runtime/src/bake.rs`, `grep -n '"--backend"' crates/bsengine-runtime/src/main.rs` | 셋 다(Unreal Lightmass, Unity Progressive, Godot LightmapGI) |
| 렌더링 | ~~동적 GI~~ 닫힘(프로브 기반 확산 + 스페큘러: 하늘 몫·레이 트레이스 반사·광택 디노이즈) | `ddgi\|voxel_?gi\|sdfgi\|global_illumination` → 0(2026-10-15) → 2026-10-19 사용자 결정: **DDGI식 프로브**, 움직이는 건 라이트·하늘·이미시브, 지오메트리는 `LightmapStatic`(라이트맵과 같은 옵트인). `LightProbeVolume::update = Once | Realtime`(+`rays_per_probe`·`hysteresis`): Realtime 볼륨은 라이트맵 GPU 트레이서(SAH BVH, 같은 라이트 공식)를 매 프레임 컴퓨트로 — 프로브마다 프레임마다 회전하는 구면 피보나치 레이, 맞은 점의 직접광 + **지난 프레임 프로브**에서 읽은 바운스(프레임이 쌓이며 다중 바운스), 결과를 L2 SH에 히스테리시스로 섞음(핑퐁 두 벌, WebGPU는 버퍼 자기 복사 금지라 carry 디스패치). 셰이딩은 기존 프로브 SH 경로 그대로(스토리지 버퍼, 최대 4096 프로브). 메시는 GPU 버퍼를 비동기 되읽기해 BVH로. 비용은 `[render] gi_rays_per_frame`(기본 2^18) 라운드로빈 예산. **가시성**(DDGI): 프로브마다 16×16 옥타헤드럴 거리 모먼트(f16 두 개) → 체비쇼프 × 뒷면 가중, 셰이딩과 바운스 둘 다 — 벽 너머 프로브의 빛이 새지 않음(벽에서 0.3 m면 누설의 1/10 미만; 0.1 m에선 1/7이 남는 DDGI 고유 한계), 법선 바이어스 0.3 × 프로브 간격(0.1이면 실제 방에서 프로브마다 밝은 반점). D3D12(FXC) 컴파일이 수 초라 파이프라인은 스레드에서 빌드, 그동안은 베이크된 프로브/없음. 데모 `games/gi-demo`(코넬 박스 + 움직이는 포인트 라이트). **스페큘러**(2026-11-27, 사용자 결정: 레이 트레이스 반사 — Lumen 반사·HDRP RT 반사 Mixed의 수렴점, 4단계): 1/4 볼륨 안에서 반사 프로브·SSR이 대체하기 전의 **하늘 스페큘러 몫을 프로브가 맡음** — 거칠기 0.6 이상은 반사 방향의 프로브 조도 × `F·brdf`(Lumen이 `MaxRoughnessToTrace` 0.4 위를 확산 GI로), 0.4 이하는 하늘 반사 × `lum(SH(r))/lum(하늘 조도(r))`을 [0,1]로(HDRP APV Reflection Probe Normalization — 거울은 하늘 무늬를 지키고 가려진 곳에서 어두워짐, 열린 하늘 아래선 ≈1), 사이는 선형. 가시성·바이어스는 표면 법선, 평가 방향만 `r` — 한 번의 8프로브 혼합에서 둘 다(`eval_probe_sh_pair_at`). 전엔 지붕 덮인 방의 금속 바닥이 하늘을 비추고 불을 꺼도 밝았음. ⚠️ 테스트 함정: L2 조도는 아주 부드러워서 "앞의 초록 벽이 비침"은 `n`으로 읽어도 통과 → 같은 빛을 카메라 뒤 벽에 둔 것과 비교(69 대 16). 확인: `grep -n "fn eval_probe_sh_pair_at" crates/bsengine-rhi-wgpu/src/realtime_gi.rs`. 2/4 **레이 트레이스 반사**: 카메라의 `RayTracedReflections`(enabled·intensity·`max_roughness` 0.4 — Lumen `MaxRoughnessToTrace`·`max_distance` 50 — HDRP 레이 길이; SSR과 같은 규약, 있으면 켜짐)이면 SSR 트레이스 바로 뒤·불투명 패스 전에 프리패스 깊이·노멀로 픽셀마다 거울 레이 하나를 실시간 GI의 BVH(정적 트리 + 움직이는 인스턴스·스킨 메시)로, 맞은 점은 GI 프로브 레이와 같은 공식(그 면의 GI 재질색 × (라이트+그림자 레이 + 프로브 바운스) + 이미시브). 같은 `ssr_tex`에 **아래로 깔아** 그림(블렌드 `src·(1−dst.a) + dst`) — SSR이 찾은 몫은 그대로, 남긴 몫만 레이가 채움(HDRP Mixed·Lumen의 순서), 메시 셰이더는 무변경(샘플 텍스처 16개 한도 무관). 빗나가거나 뒷면이면 아무것도 안 채움 → 반사 프로브·1/4의 하늘 몫. 거칠기는 `max_roughness`까지 전부, 0.2 뒤 0(1/4의 0.4→0.6 혼합과 같은 띠). 프래그먼트 단계 스토리지 버퍼 4개(nodes·tris·probes·instances — WebGPU 다운레벨 한도 정확히). 파이프라인은 스레드 빌드(FXC 5.2 s), 디바이스당 하나. 실시간 볼륨이 없으면 경고 한 번, SSR만. 노멀 프리패스는 SSR 또는 RT면. ⚠️ 테스트 함정: `tests/realtime_gi.rs`의 하네스가 `render_frame`의 `unjittered_view_proj`에 항등 행렬을 넘기고 있어 화면 공간 패스의 위치 복원이 전부 틀렸음(레이가 전부 빗나감) → 카메라 행렬로; 같은 장면을 연달아 재면 프로브가 계속 수렴해 값이 달라짐 → 비교마다 새 장면 또는 같은 프레임 수; 맞은 점 직접광을 빼도 "램프 켜면 따뜻함"은 프로브 바운스로 통과 → 작은 가리개의 그림자(프로브 간격보다 작음)로. **한계**: 맞은 면은 GI 재질색(텍스처 없음 — Lumen 서피스 캐시류 근사), `ExcludeFromGi`는 반사에 없음(광택 면의 흐림은 3a에서 해소). 확인: `grep -n "fn fs_rt" crates/bsengine-rhi-wgpu/src/rt_reflections.rs`. 3a/4 **광택 면**(2026-11-27): 픽셀마다 프레임당 한 방향을 GGX 가시 법선 분포에서 뽑음(Heitz 2018 VNDF — HDRP·Unreal RT 반사와 같음, 프레임마다 회전) → 트레이스·시간 누적·합성 세 패스. 시간 누적은 SSGI와 같음(속도 버퍼 재투영, 없으면 깊이와 지난 카메라, 기록 깊이와 5% 넘게 다르면 히스토리 버림, 히스토리 두 벌 핑퐁, 이번 프레임 몫 0.1). 거칠기 0.05 이하(거울)는 누적 안 함 → 0.2에서 0.1 — 거울엔 평균낼 노이즈가 없고, 움직이는 물체의 반사가 끌림. 측정: 반쪽 빨강 벽의 경계 폭 거울 0픽셀 대 거칠기 0.4 23픽셀, 연속 프레임 깜빡임 히스토리 56 대 없음 199. ⚠️ 테스트 함정: 두 사각형을 나란히 붙이면 이음새로 레이가 빠짐 → 벽 앞에 카드를 띄움; 프로브가 각 색을 반대편에 옮겨 `r/(r+b)` 비율로는 순수한 쪽도 "중간" → 채널 차 100; 거친 금속 패널은 1/4의 프로브 대체로 스스로 빨개짐 → "처음부터 있던 장면"과 비교. 3b/4 **공간 필터·반해상도**: 트레이스·히스토리·필터가 가로세로 절반(기본; `RayTracedReflections::full_resolution`으로 끔 — HDRP RT 반사·이 엔진 SSGI와 같음), 각 트레이스 픽셀은 2×2 블록의 첫 픽셀을 늘 같은 자리로, 히스토리는 트레이스 픽셀 좌표로 읽음(SSGI의 1/4 픽셀 어긋남 함정). 시간 누적 뒤 5×5 공간 필터 — 거리 가우스(σ = 거칠기 0.05→0.3에서 0→2 트레이스 픽셀, 거울은 안 흐림) × 깊이 가중 × 법선 가중; 합성은 주변 트레이스 넷을 쌍선형 × 깊이 가중으로 올리고 넷 다 다른 깊이면 아무것도 안 채움. 측정: 2차 차분 잡음 필터 1.7 대 없음 8.7; 거울 앞 좁은 패널 — 깊이를 무시하면 패널의 "반사 없음"이 거울 쪽으로 번져 파랑 71→179. ⚠️ 테스트 함정: 표준편차는 흐림의 기울기까지 잼 → 2차 차분; 포화된 채널(빨강 246)로는 잡음이 안 보임; 번짐은 패널→거울 방향이 더 큼(트레이스 안 하는 면의 0이 이웃을 끌어내림); 깜빡임 "최대 변화"는 픽셀 하나가 정해 llvmpipe에서 실패(#2100) → 평균. 4/4 **데모·벤치**(2026-11-30): `games/gi-demo` 바닥에 광택 금속 패널(거칠기 0.15)과 카메라 `RayTracedReflections` — 끄면 패널이 검음(지붕 덮인 방이라 1/4가 하늘 반사를 0으로 줄임, 비출 것이 화면 밖), 켜면 바위·공·초록 벽의 빛이 비침(`--test` 스크린샷으로 확인). 릴리스 1080p(RTX 3060, 화면 전체가 트레이스하는 거울 방 — 최악): 거울 0.83~0.87 ms, 거칠기 0.3 반해상도 0.93~0.95 ms, 풀해상도 2.08~2.14 ms, 공간 필터는 그중 0.02 ms(`bench_rt_reflections`). **남은 것**: 맞은 면의 텍스처(서피스 캐시), 반사 안의 `ExcludeFromGi` 물체. **없음**: 비활성 프로브 분류(가시성이 묻힌 프로브를 이미 0으로 만들고 레이를 건너뛰지 않으므로 효과 없음 — RTXGI에선 성능용); 스크린 스페이스 GI는 아래(2026-10-22). 2026-10-22 **스크린 스페이스 GI** 진행 중(사용자 결정: 레이 마칭 — Unity HDRP SSGI·Unreal Lumen 스크린 트레이스의 수렴점, Godot SSIL식 지평선 방식 기각). 메시 경로가 샘플 텍스처 16개 한도라 메시 셰이더에서 SSGI를 읽을 수 없어 합성 방식: 1/4 불투명 패스가 GI 반사율(albedo×kd×오클루전)과 그것이 받은 간접 확산광(하늘·프로브·라이트맵)을 MRT로 씀 — 6개 값을 rgba16f(빛 + 반사율 R)·rg16f(반사율 GB)에 나눠 담아 샘플당 32바이트(WebGPU 기본 한도) 정확히; `rgba8unorm`은 WebGPU가 8바이트로 셈. 투명·터레인·커스텀 셰이더는 마스크(0). 2/4 트레이스와 합성: 카메라의 `ScreenSpaceGlobalIllumination`(rays 4·steps 24·stride 0.2·thickness, 있으면 켜짐 — SSR과 같은 규약)이면 픽셀마다 코사인 가중 레이를 깊이 버퍼로 행진(SSR과 같은 방식, 프레임마다 회전), 맞은 곳의 이번 프레임 HDR 빛을 가져와 `ΣL/N`(셰이딩이 조도를 E/π로 두므로 π 없음 — 있으면 바닥끼리 비추는 곳이 π배 밝아졌음)과 맞은 비율을 냄; 합성은 `색 + 반사율·추적광 − 비율·간접광`으로 맞은 방향 몫만 **대체**(HDRP SSGI와 같음 — 검은 벽 옆 바닥은 어두워짐). ⚠️ 비스듬한 면에서 레이가 출발 직후 자기 면 뒤로 읽히는 픽셀 양자화 오검출 → 출발 면의 평면 반 걸음 안의 '적중'은 버림. 반사(SSR)보다 먼저. 3/4 디노이즈(HDRP·Unreal SSGI 디노이저의 수렴점): **시간** — 히스토리 두 벌(rgba16f 빛·비율 + rg16f 뷰 깊이)을 핑퐁, 같은 면의 지난 위치를 속도 버퍼로(속도 없는 픽셀은 깊이와 지난 카메라로 — TAA와 같은 재투영) 찾아 10%씩 섞고, 지난 프레임이 그 자리에 기록한 깊이가 지난 카메라로 본 이 점의 깊이와 5% 넘게 다르면(새로 드러난 면, 첫 프레임, 리사이즈) 히스토리를 버림 — 껐다 켜도 처음부터(그사이 빛이 바뀌어도 아무것도 안 움직였으면 깊이 검사는 모름);**공간** — 5×5, 거리 가우스 × 깊이 가중(`exp(-|Δw|/0.02w)`) × 법선 가중(`dot^16`)으로 경계 너머 빛이 번지지 않음. 레이 2개로 프레임이 쌓이면 노이즈 0.6배 미만, 평균은 레이 16개 한 프레임과 5% 안. ⚠️ 테스트 함정 네 가지: 첫 프레임과 비교하는 기준은 같은 프레임 번호여야(레이 회전이 프레임마다 다름);벽이 서 있던 자리가 배경이면(뒤에 아무것도 없음) 시간 패스가 손대지 않아 거부를 지워도 통과 → 뒤에 먼 벽; 제 평면 안에서 미끄러지는 판은 속도를 무시해도 같은 깊이를 찾아 통과 → 겹치지 않는 두 자리를 오감; 톤 매핑 없는 8비트에서 1 넘는 이미시브는 255에 잘려 차이를 가림. 4/4 **반해상도**(HDRP "Full Resolution" 꺼짐·Godot SSIL `half_size`가 기본인 것과 같음, `full_resolution`으로 끔): 트레이스·시간·공간 패스가 가로세로 절반 — 각 트레이스 픽셀은 2×2 블록의 첫 픽셀을 늘 같은 자리로 표본(프레임마다 돌리면 경계에서 표본이 두 면을 오가 5% 깊이 거부가 매 프레임 히스토리를 버림), 합성이 주변 네 트레이스를 쌍선형 × 깊이 가중으로 풀해상도에 올림(조인트 바이래터럴), 넷 다 다른 깊이면(트레이스 픽셀보다 얇은 것) 대체하지 않고 원래 빛 그대로(가장 가까운 것을 빌리면 뒤 벽 빛이 기둥에 칠해짐). ⚠️ 히스토리는 반해상도 텍셀 좌표로 읽어야 함 — 풀해상도 uv 그대로면 표본이 텍셀 중심에서 1/4 어긋나 경계 너머 빛이 히스토리에 섞임(판 옆 바닥 −0.047). 릴리스 1080p(RTX 3060, 기본 레이 4·스텝 24): 반해상도 1.3~1.7 ms, 풀해상도 4.9 ms(`bench_ssgi`). 에디터·MCP는 리플렉션 경로 그대로(타입 경로로 붙이고 필드 편집 → 트레이스 크기까지 테스트). **아직**: 하이-Z(반해상도에서 트레이스가 약 1 ms라 미룸 — 스텝을 늘려 먼 데까지 닿게 할 때 필요). 2026-10-23 **다중 바운스**: SSR이 쓰는 지난 프레임 HDR(SSGI 합성 뒤 복사 — SSR이나 SSGI가 켜진 프레임마다, 안 켜진 프레임이면 무효)에서 히트의 빛을 읽음 → 그 빛은 이미 GI를 받은 것이라 프레임마다 한 바운스씩 더해짐(HDRP의 이전 프레임 컬러 피라미드와 같음), 알베도 몫만 남으니 수렴(바닥 R 0.234→0.288, 12→24프레임 증가가 0→12보다 작음). 지난 프레임이 없거나 히트가 그 시야 밖이면 이번 프레임 HDR(한 바운스) — 없음이 아니라. ⚠️ 시야 밖 테스트는 카메라를 뒤로 돌리면 깊이(w≤0)가 먼저 걸러 화면 범위 검사가 안 불림 → 옆으로 돌려 앞에 있되 시야 밖인 히트로. 2026-10-21 **적응형 프로브 브릭**(사용자 결정 — Unity APV·Unreal Volumetric Lightmap·Godot LightmapGI의 수렴점): `LightProbeVolume::placement = Adaptive`(+`min_probe_spacing` 0.5·`max_probe_spacing` 4.5)면 상자를 4×4×4 프로브 브릭으로 채우고 `LightmapStatic` 지오메트리가 지나는 브릭만 27개로 쪼갬 — 레벨마다 3배(Unity 비율, 최대 4레벨), 자식 브릭이 부모 격자 한 칸과 정확히 겹쳐 굵은 레벨의 프로브가 고운 레벨 격자점이기도 함. 프로브는 격자점마다 하나(이웃 브릭이 면을 공유 — 같은 레벨 안엔 이음매 없음, 레벨 경계엔 Unity·Unreal과 같은 T-접합). 예산(`MAX_ADAPTIVE_PROBES` 32768·`MAX_PROBE_BRICKS` 4096)을 넘는 레벨은 통째로 안 쪼갬(경고), 최상위만으로 넘치면 전체를 더 굵게. 2026-10-22 프로브 버퍼가 필요할 때만 자람: 기본 4096(9.7 MiB, 격자는 그대로 이 한도) → 적응형 레이아웃이 넘으면 2의 거듭제곱으로 키우고(최대 32768, 약 78 MiB — WebGPU 기본 바인딩 한도 128 MiB 안) 장면 바인드 그룹을 다시 만듦; 셰이더의 모든 표 위치는 헤더의 `capacity`에서 계산. 릴리스 벤치(퍼니스 + 바닥 패널 100장, 레이 예산 2^18): 4096 격자 2.55 ms/프레임, 같은 상자 적응형 16336 프로브(이전엔 4096에서 잘려 1000) 3.63 ms — 늘어난 몫은 매 프레임 모든 프로브를 옮기는 carry 패스. 셰이딩·업데이트·바운스는 같은 조회(`probe_cell`: 최상위 브릭에서 27분 트리를 내려가 브릭 안 8 코너) — 가중치·가시성·재배치는 브릭 간격으로 같은 규칙. 정적 집합이나 볼륨이 바뀌면 다시 쪼개고 프로브를 새로 시작. 램프 아래 빛 웅덩이: 굵은 격자(0.75)는 놓치고, 바닥 주변이 고운 브릭은 촘촘한 격자(0.25)와 픽셀까지 같음(프로브 1048 대 1900). 2026-10-22 **베이크된 브릭**(Unity APV·Unreal VLM이 라이트맵과 같이 굽듯): `Adaptive` + `Once` 볼륨은 `bsengine-runtime --bake`가 라이트맵과 함께 — 실시간과 같은 규칙으로 브릭을 쪼개고 프로브마다 고정 피보나치 레이 1024개(라이트맵 베이크의 라이트·하늘·바운스)로 L2 SH와 16×16 가시성 모먼트(실시간 업데이트와 같은 가중·범위·f16 패킹)를 구해 `assets/lightmaps/<씬>/probes.bin`(레이아웃 포함, `BSPROBE1`)에 씀, `.lightmaps`의 `probes`가 볼륨 이름과 파일을 가리키고 쿡이 따라감. 씬 로드가 볼륨에 `BakedLightProbes`를 붙이고 `feed_baked_probes`가 파일을 한 번 읽어 표면에 넘김 → 실시간 볼륨이 없으면 그리드가 그 프로브를 담고(가시성 포함) 래스터 베이크는 안 돎; 아직 안 구웠으면 격자로 굽고 `--bake` 안내 경고. 실시간 볼륨이 돌다 멈추면 다시 올림. 2026-11-09 **에디터 표시**(사용자 결정: 3D 구 — Unity APV 렌더링 디버거 "Display Probes"·Unreal Volumetric Lightmap 쇼 플래그): 뷰포트 툴바 토글(`InspectorState::show_light_probes`, 기본 꺼짐, 편집·정지 중에만)이면 셰이딩이 읽는 프로브 버퍼의 모든 프로브를 구로 — 위치는 셰이딩과 같은 표(브릭 프로브 표·격자 인덱스·재배치 오프셋), 각 구는 그 프로브 자신의 SH로 법선마다 E/π(흰 램버트 면이 그 프로브만으로 받는 빛), 반지름은 프로브 간격의 0.15라 브릭 레벨이 크기로 보임; 구운 브릭·격자·실시간 볼륨 모두, 장면 깊이에 가려지고 톤매핑을 같이 받음, 파이프라인은 처음 켤 때 빌드. 브릭 와이어 박스(Unity "Display Bricks")는 없음. 확인: `grep -n "fn fs_probe" crates/bsengine-rhi-wgpu/src/probe_display.rs`. 2026-11-30 **베이크된 브릭의 재배치**(Unity APV "Virtual Offset"이 굽기 때 하는 일, 이 엔진은 실시간과 같은 DDGI 규칙): 굽기 전에 프로브마다 실시간의 고정 레이 32개·규칙을 항목 그대로 CPU에서 변화가 없을 때까지(최대 32단계) 적용 → 옮긴 자리에서 SH·모먼트를 굽고 오프셋을 파일에(`BSPROBE2`, `BSPROBE1`은 오프셋 0으로 계속 읽음), 업로드가 셰이딩이 읽는 오프셋 자리에 씀. 벽 뒤 0.1에 선 경계 프로브: 재배치 없이 구우면 뒷벽 가장자리 링이 실시간보다 33 어두움, 재배치하면 링마다 1 이내. ⚠️ 실시간 규칙은 면에서 1/4 간격으로 점근 수렴하다가 반올림으로 1/4 아래가 되면 다시 튕겨 다른 같은 거리 자리로 감(프로브 133: 9~14프레임 굽기와 같은 자리, 15프레임에 0.1 이동) → 굽기와 비트 일치가 아니라 "같이 움직임/같이 안 움직임 + 1/4 간격 안 + 90% 이상 같은 자리"로 테스트. 캡처로 굽는 격자 볼륨은 재배치 없음(그대로). 확인: `grep -n "fn relocate_step" crates/bsengine-bake/src/probe_bake.rs`. 확인: `grep -n "pub fn bake_probes" crates/bsengine-bake/src/probe_bake.rs`, `grep -n "pub fn build" crates/bsengine-bake/src/probe_bricks.rs`, `grep -n "fn probe_cell" crates/bsengine-rhi-wgpu/src/realtime_gi.rs`. 2026-10-20 **프로브 재배치**(DDGI relocation, RTXGI식): 프로브마다 회전하지 않는 고정 레이 32개로, 뒷면이 25% 넘으면 가장 가까운 뒷면 너머로, 앞면에 간격 1/4보다 가까우면 가장 열린 쪽으로, 여유가 있으면 격자점 쪽으로 — 각 축 간격의 0.45 안에서. 오프셋은 SH·모먼트처럼 두 벌(carry), 추적·셰이딩 둘 다 옮긴 위치. gi-demo 벽 경계의 물결 띠가 사라짐(구 주위 원반·벽 띠·바위의 별 모양은 GI가 아니라 SSAO 결함이었고 같은 날 고침). 2026-10-20 **움직이는 지오메트리**(사용자 결정: 기본 참여 — Lumen·RTXGI, Unreal 프리미티브의 "Affect Dynamic Indirect Lighting" 기본 켜짐과 같음; Unity Enlighten은 정적만): `LightmapStatic`이 아닌 모든 렌더러가 매 프레임 그 자리에서 차폐·바운스, `ExcludeFromGi`로 뺌(숨김도 제외. 2026-10-23 **스킨 메시도 참여**(사용자 결정: BVH refit — Unreal이 스킨 메시의 레이 트레이싱 지오메트리를 매 프레임 refit하는 것, DXR·Vulkan BLAS "update"와 같음; 본 캡슐 프록시·SSGI만 맡기기는 기각): 스킨 메시의 트리는 처음 읽어 온 자세로 한 번 짓고 모양은 고정, 매 업데이트 스키닝 출력 정점을 풀에 복사 → 삼각형 다시 씀(면 법선을 정점 법선 쪽으로 돌림, CPU 빌드와 같은 규칙) → 깊이별로 깊은 데부터 노드 상자 refit(디스패치 하나에 한 깊이, 모든 스킨 트리를 함께) → 인스턴스의 월드 상자를 루트 상자 × 모델로 GPU가 덮어씀. 자세가 지은 자세에서 멀어지면 상자가 느슨해질 뿐(느려지지 틀리지 않음). ⚠️ WebGPU 다운레벨 기준이 스테이지당 스토리지 버퍼 4개라 refit을 셰이더 세 개로 나눔(각자 셋만 바인딩); ⚠️ 테스트 픽스처: 삼각형 2개짜리 사각형은 트리가 잎 하나라 "잎만 refit"·"깊이 순서 거꾸로"·"둘째 자식 루트 오프셋 빠짐"이 다 살아남음 → 16×16 격자(512개, 깊이 ≥4를 전제로 단언); 접힌 격자를 강체 메시와 비교할 땐 재배치 이력이 달라 접힌 밑 프로브 둘만 1.8 차이(나머지 여섯은 비트까지 같음) → 접기 전 재배치를 끄고 두 업데이트. 릴리스(RTX 3060, 4096 프로브 × 64 레이): 2048삼각형 스킨 메시 8개 +0.9 ms, 32개 +3.0 ms(같은 수의 작은 강체 인스턴스는 +1.0 ms — 차이가 스키닝·refit·큰 메시 트레이스를 합친 상한). 확인: `grep -n "struct SkinnedRefit" crates/bsengine-rhi-wgpu/src/realtime_gi.rs`). 2단계 트레이스 — 메시마다 자기 공간 BVH를 한 번 빌드해 정적 트리 뒤에 붙이고, 인스턴스(역변환·법선 행렬·월드 AABB·재질, 176 B)를 매 업데이트 업로드; 레이는 정규화하지 않은 역변환으로 들어가 t가 월드와 같음. 움직여도 되읽기·재빌드 없음(새 메시가 처음 나올 때만). 상위 레벨은 목록이라 레이마다 인스턴스 박스를 전부 검사 → 최대 `MAX_GI_INSTANCES`(256), 넘으면 볼륨에 가까운 순. 그림자 레이(`occluded`)도 인스턴스에 막힘. gi-demo의 공이 굴러다니며 간접 그림자를 끌고 다님. 확인: `grep -n "pub fn dynamic_rows" crates/bsengine-render/src/gi_scene.rs`, `grep -n "pub struct ExcludeFromGi" crates/bsengine-core/src/exclude_from_gi.rs`. 확인: `grep -n "pub enum ProbeUpdate" crates/bsengine-core/src/light_probe.rs`, `grep -n "fn cs_update" crates/bsengine-rhi-wgpu/src/realtime_gi.rs` | Unreal Lumen, Godot SDFGI/VoxelGI, Unity APV(확산만) |
| 렌더링 | ~~에어리어 라이트~~ 닫힘(사각형; 2026-10-13부터 그림자 옵트인; 2026-11-05 튜브 `RectLight::shape = Tube` -- 로컬 x로 `width` 길이·`height` 지름의 원기둥, 사방으로 비춤, Heitz·Hill 2017 선형 광원 LTC(HDRP Tube, Unreal Source Length), 그림자 없음, 포그·베이크·실시간 GI 포함. 짧고 굵은 튜브는 선 근사라 반지름/거리의 절반쯤 어두움. 원반은 HDRP·Unity 모두 베이크 전용이라 실시간 없음; 확인: `grep -n "fn ltc_line" crates/bsengine-rhi-wgpu/src/area_light.rs`) | `area_?light\|rect_?light` → 0 → 2026-10-01 `RectLight`(core): 엔티티 중심, 로컬 x로 `width`·y로 `height`, 로컬 -z로 비춤(스포트와 같음), 단면, `range`에서 Unreal/Frostbite 창 함수로 사라짐. LTC(Heitz 2016): 사각형을 GGX 로브가 코사인이 되는 공간으로 옮겨 지평선에서 **정확히 클리핑**(논문의 `ClipQuadToHorizon`, 꼭짓점 0/3/4/5) 후 변 적분. 변 적분·프레넬 분리·테이블 배치는 three.js(MIT)를 따르되 three.js의 구 근사(Hill 2016)는 안 씀 -- 정면으로 마주한 패널에서만 정확하고, 벽에 반쯤 묻힌 패널에서 빛을 1/3 더 줬음. LTC 테이블은 저자들 것(BSD), half float(`crates/bsengine-rhi-wgpu/src/ltc/*.bin` -- 32비트 float 텍스처는 WebGPU에서 필터 불가). 강도는 패널 휘도라 큰 패널이 더 밝음(Unreal·HDRP nits 옵션). 메시·터레인 셰이더, 최대 4개(`MAX_RECT_LIGHTS`). 정확도: 평행 사각형의 해석적 폼 팩터와 3% 이내(측정 1% 안팎), 수직 패널은 수치 적분과 5% 이내. **그림자 없음**(Unreal·HDRP는 있음), 원판·튜브 모양 없음(HDRP), 프로브 베이크에 안 들어감. 2026-10-14 **볼류메트릭 포그**에도(Unreal·HDRP 사각 라이트처럼): 포그엔 법선이 없어 LTC 대신 패널이 채우는 **입체각** × 방사휘도 × 위상(패널 중심 방향) — 등방 위상이면 정확한 적분, 비등방이면 근사. 한쪽 면만, 같은 범위 창, `shadows`면 같은 그림자 맵(하드 필터). 포그 주입 컴퓨트가 장면 셰이더의 바인딩 14를 공유(`rect_light_decl_wgsl!`, LTC 테이블은 안 묶음). 확인: `grep -n "fn rect_light_radiance" crates/bsengine-rhi-wgpu/src/area_light.rs`, `grep -n "fn rect_solid_angle" crates/bsengine-rhi-wgpu/src/post_process.rs` | Unreal Rect Light, Unity HDRP Area Light; Godot 없음 |
| 렌더링 | ~~HDR 디스플레이 출력~~ 닫힘(HDR10·scRGB·디스플레이 밝기 자동) | `hdr_output\|bt2020\|hdr10` → 0 → 2026-10-20 `[render] hdr_output`·`hdr_paper_white_nits`(기본 200)·`hdr_max_nits`(기본 1000) → `HdrOutputSettings`(Unity HDR Output·Unreal `r.HDR.EnableHDROutput`처럼 옵트인 프로젝트 설정). 서피스가 `Rgba16Float`를 내주면 그 스왑체인으로 — wgpu가 scRGB로 표시(Vulkan EXTENDED_SRGB_LINEAR, Metal EDR, DXGI FP16), 1.0 = 80 nits. 톤매핑은 장면 선형 1.0까지 **SDR 곡선 그대로**(중간 톤이 SDR과 같음) + 그 위로 값·기울기를 맞춘 지수 어깨가 최대 밝기까지(k·f(x/k)로 늘리면 ACES 토 때문에 중간 회색이 절반으로 떨어짐), SDR 흰색 = 페이퍼 화이트. 그레이딩·LUT는 SDR 범위(0..1)에만, 하이라이트 초과분은 보존. FXAA·SMAA는 루마를 페이퍼 화이트로 나눠 지각 공간으로(어두운 가장자리에서 결정이 SDR과 같음). UI는 8비트 sRGB 레이어에 그려 페이퍼 화이트로 합성(egui-wgpu는 비 sRGB 대상에 감마 값을 씀; Unreal `r.HDR.UI.Level`과 같은 방식). 스크린샷은 SDR로 변환. 실행 중 전환 없음(시작 시 포맷 결정). 2026-10-26 **HDR10**(wgpu 30의 `SurfaceColorSpace::Bt2100Pq`): `hdr_output_format = "auto"|"hdr10"|"scrgb"`, auto는 디스플레이가 내주면 HDR10(Unreal ST-2084·Unity HDRP R10G10B10A2 기본과 같음; Godot은 scRGB), 없으면 scRGB, 둘 다 없으면 SDR. "내준다"는 포맷이 아니라 색 공간으로 판단(sRGB로만 설정되는 FP16 스왑체인을 HDR로 오인하던 것 수정). HDR10에서는 후처리 체인이 같은 scRGB 프레임을 별도 텍스처에 쓰고, 출력 패스(`hdr_output::PqOutput`)가 UI를 선형으로 합성 → BT.709→BT.2020(BT.2087) → PQ(ST 2084)로 `Rgb10a2Unorm` 스왑체인에. 테스트: `pixels_hdr`의 기존 검사 전부를 두 신호로 실행(HDR10은 CPU에서 scRGB로 복호), HDR10 코드값을 직접 — 페이퍼 화이트 200 nits = 592, BT.709 빨강 = 543/333/224. 2026-10-26 **디스플레이 밝기 자동**: `hdr_paper_white_nits`·`hdr_max_nits`를 빼면 디스플레이 값(wgpu 30 `display_hdr_info`; Unity·Unreal·Godot 모두 디스플레이 값을 읽음) — Windows는 SDR 흰색(밝기 슬라이더)·최대 nits, macOS는 EDR 헤드룸, 보고가 없으면 200/1000; 프로젝트 값이 우선(`resolve_hdr_levels`). macOS EDR에서 scRGB 1.0 = 시스템 SDR 흰색이므로 SDR 흰색 = 1.0, 최고점 = 현재 헤드룸(#1988은 200/80 = 2.5로 데스크톱 흰색의 2.5배였음). 생성 시와 리사이즈마다 다시 읽음, 아무것도 모르는 응답(메인 스레드 밖의 Metal)은 무시. OS가 HDR 모드가 아니라고 하면(`high_dynamic_range: Some(false)`) SDR — DXGI는 SDR 모니터에도 PQ·scRGB 스왑체인을 내줌(이 머신 실측: 270 nits, SDR); Unity·Unreal·Godot과 같음. **없음**: HDR 메타데이터(MaxCLL — wgpu가 안 씀), 웹(WebGPU HDR 캔버스), 실제 HDR 디스플레이 검증(테스트는 오프스크린 값으로). 확인: `grep -n "fn hdr_curve" crates/bsengine-rhi-wgpu/src/post_process.rs` | Unity·Unreal; Godot 4.x 진행 중 |
| 콘텐츠 | ~~로컬라이제이션~~ 닫힘 | `locali[sz]ation\|string_?table` → 0 → 2026-09-30 `bsengine_core::Localization`: Godot식 CSV 문자열 테이블(`keys,en,ko`, `_` 열은 주석, 빈 칸은 미번역), `[localization] tables/default_locale/locale="auto"`(시스템 로캘 → 테이블에서 정확히/같은 언어로 매칭, `sys-locale`), 조회 체인 로캘 → 언어 → 기본 → 키 자체(Godot처럼 화면에 드러남), `{name}` 플레이스홀더. 스크립트 `tr/setLocale/getLocale/getLocales`(스냅샷이 즉시 바뀜). 테이블은 `--package`와 `cook_project` 둘 다 루트로 포함, pak에서 읽음. 2026-10-07 **복수형·select**: 문자열 테이블 텍스트에 ICU MessageFormat(Unreal 텍스트 포맷·번역 도구 공통) -- `{n, plural, =0 {...} one {# item} other {# items}}`(정확한 `=N` → CLDR 범주 → `other`, 케이스 안의 `#`은 수), `{g, select, female {...} other {...}}`, 케이스 안에 자리표시자·중첩 가능, 해석 못 하면 쓰인 그대로 남김. `plural_category`가 CLDR 기수 규칙(영어형·프랑스형·러시아/우크라이나·폴란드·체코/슬로바키아·아랍·루마니아·복수 없음 CJK 등, 미등록은 영어형). 규칙은 텍스트가 **실제로 나온** 언어의 것(폴백한 영어 텍스트엔 영어 규칙 -- ICU·Unreal과 같음, `Localization::tr_args`). 스크립트 `Bsengine.tr(key, {n: 5})` 그대로. 2026-10-08 **UI 자동 번역**(Godot `auto_translate`): 라벨·버튼·패널 제목·입력 힌트·HUD 줄의 텍스트가 키면 그리는 순간 현재 로캘 번역으로(`Localization::translate_ui`, 렌더러가 `UiState::with_display_text` 사본을 그림) -- 스크립트가 넣은 상태는 키 그대로라 로캘 전환이 다음 프레임에 다시 번역, 키가 아닌 텍스트(점수·이름)는 그대로, 입력값은 번역 안 함. 기본 켜짐(Godot와 같음), `[localization] auto_translate = false`로 끔. 그려진 텍스트는 `WgpuSurface::last_ui_texts`로 관측. 2026-11-07 `[ui] fonts`: 프로젝트 폰트를 egui 기본 폰트 앞에(첫 폰트가 본문, 없는 글자는 다음 폰트 → 기본 폰트 순 — Godot 커스텀 폰트+폴백, TextMeshPro 폴백 목록), 패키징·웹 포함; 이전엔 기본 폰트에 한글·가나·한자가 없어 번역이 같은 상자 줄로 그려졌다. 2026-11-09 `[ui.locale_fonts]`(`ja = [...]`, `zh-CN = [...]`): 현재 로캘의 항목(정확히 → 언어만, 문자열 조회 체인의 앞 두 단계)이 `[ui] fonts` 앞에 — Unreal 컴포짓 폰트의 서브 폰트 컬처(같은 한자 코드 포인트를 일본어·중국어가 다르게 그림), Unity는 로컬라이제이션 에셋 테이블로 폰트 에셋 교체, Godot은 리소스 리맵. `setLocale`의 다음 프레임에 바뀜, 같은 폰트로 끝나는 전환(`en`→`fr`)은 egui 아틀라스를 다시 만들지 않음; 모든 로캘의 폰트가 패키징되고 시작 때 읽힘(나중에 바꿀 로캘의 폰트가 빠진 빌드도 시작에서 멈춤). 확인: `grep -n "pub fn for_locale" crates/bsengine-core/src/ui_fonts.rs`. 2026-11-10 **에디터 Localization 패널**(Unity String Table 창 — 키 × 로캘 격자; Unreal Localization Dashboard는 같은 테이블 위의 수집·컴파일 파이프라인, Godot은 편집기 없이 CSV 임포트): `[localization] tables`의 테이블을 골라 칸을 바로 편집, 빈 로캘 칸은 강조되고 열 머리에 "(N missing)", 키·텍스트 검색, 키 추가·삭제, 로캘 열 추가(정규화해서). 파일을 **쓰인 그대로** 편집 — 헤더·`_` 주석 열·행 순서·CRLF·BOM을 지키고 필요한 칸만 따옴표(`localization::write_csv`, 파서와 왕복 테스트)라 저장 diff는 바뀐 칸뿐; 게임이 거부할 테이블(키 중복)은 쓰지 않음. 저장하면 모든 테이블을 디스크에서 다시 읽어 실행 중인 게임의 `Localization`에 넣음(`Localization::reload_tables` — 로캘·설정 유지, 읽기 실패면 이전 텍스트 유지) → 재시작 없이 다음 프레임에 바뀜. 확인: `grep -n "pub struct LocalizationPanel" crates/bsengine-rhi-wgpu/src/panels/localization.rs`. 2026-11-10 **테이블 핫 리로드**(Unity·Godot은 바뀐 CSV를 다시 임포트): 에셋 워처의 `AssetFileChanged`가 `Localization::sources()`의 파일을 가리키면 같은 리로드를 요청 — 에디터 없이 창 모드 게임에서도(행동 트리처럼). 패널은 열린 테이블이 편집 없으면 다시 읽고, 편집 중이면 "changed on disk"만 알리고 Reload(디스크 쪽)·Save(내 쪽)에 맡김(Godot 스크립트 편집기·Visual Studio 방식); 자기 저장의 워처 메아리는 내용 비교로 무시. `assets/` 밖 테이블은 감시되지 않음(Reload로). 확인: `grep -n "fn localization_tables_changed_on_disk" crates/bsengine-render/src/plugin.rs`. 2026-11-11 **번역 미리보기용 로캘 전환**(Unity 게임 뷰의 로캘 메뉴, Godot의 "Preview Translation"): 패널 툴바의 로캘 메뉴가 테이블의 로캘 중 하나로 게임의 로캘을 바꿈 — 스크립트의 `setLocale`과 같은 효과(텍스트·`[ui.locale_fonts]`·복수형), 한 번 적용이라 이후 스크립트의 `setLocale`이 이김. 메뉴는 게임의 현재 로캘을 되읽어 보여 주므로 스크립트가 바꾼 것도 보임; 저장으로 추가된 로캘은 그 업데이트에 메뉴에 나타남. 확인: `grep -n "pub fn sync_localization_locale" crates/bsengine-rhi-wgpu/src/panels/localization.rs`. 2026-11-11 **위젯별 폰트**(Unity TextMeshPro의 텍스트별 폰트 에셋, Unreal 위젯의 Font, Godot Control의 테마 폰트): `project.toml`의 `[ui.font_families]`(이름 → 폰트 목록)를 위젯 setter의 `opts.font`로 고름 — 레이블·버튼·패널 제목·입력 모두; 컨테이너에 주면 그 안의 위젯이 상속(Godot 테마처럼, 컨테이너는 텍스트를 그리지 않으므로). 패밀리 폰트 뒤에 현재 로캘의 폰트와 `[ui] fonts`가 폴백으로 붙어 패밀리에 없는 글자도 그려짐. 없는 패밀리 이름(오타, 또는 자체 폰트를 쓰는 에디터)은 egui 패닉 대신 UI 폰트로 그리고 경고 한 번. 패키징·시작 시 읽기는 다른 폰트 목록과 같음. 확인: `grep -n "pub fn font_of" crates/bsengine-core/src/ui_state.rs`. 2026-11-12 **로캘별 에셋 대체**(Godot의 Localization Remaps, Unreal의 컬처별 `L10N` 폴더 — 둘 다 원본 경로를 로드할 때 바꿈; Unity Asset Tables는 키로 부르므로 씬에 저장된 경로엔 못 씀): `project.toml`의 `[localization.remaps]`(`"assets/ui/logo.png" = { ko = "assets/ui/logo_ko.png" }`)를 적으면 씬·컴포넌트·스크립트는 원본 경로를 그대로 쓰고 엔진이 로드할 때 대체 — 로캘 정확히 → 언어만 → 원본(기본 로캘은 원본이 곧 그 에셋). 텍스처는 `TextureCache`를 거치는 전부(머티리얼·UI 이미지·데칼·쿠키·라이트맵·스카이박스·터레인 레이어)가 시작 로캘이면 원본을 읽지 않고, `setLocale`이면 **같은 GPU id**에 새 픽셀로 바뀜(핫 리로드와 같은 경로라 머티리얼이 다시 요청하지 않아도 됨; 대체가 로드 실패면 이전 이미지 유지 + 경고). 소리는 다음 `playSound`부터(재생 중인 소리는 시작한 언어로 끝남). 모든 로캘의 대체가 패키징·`cook_project`에 포함되고 시작 때 존재를 검사(없으면 시작에서 멈춤). 확인: `grep -n "pub fn set_localized_assets" crates/bsengine-render/src/texture_cache.rs`. 2026-11-12 같은 리맵이 **메시·셰이더·비디오**에도: glTF는 시작 로캘의 대체를 요청하고, `setLocale`이면 새 파일을 옆에 로드해 도착하면 첫 로드가 기록한 **같은 메시·텍스처 id**로 다시 빌드(핫 리로드의 `rebuild_gltf` 그대로 — 엔티티 생성·삭제 없음, 구조가 다르면 겹치는 부분만 + 경고; 로드 중에 바뀐 로캘은 도착 때 따라감). LOD 단계는 요청 때만 대체. 커스텀 셰이더는 대체 소스를 원래 경로 키로 컴파일 — 새 소스가 컴파일될 때까지(안 되면 계속) 이전 파이프라인이 그림. 비디오는 대체 파일을 재생하고 로캘이 바뀌면 새 언어 파일로 처음부터(Unity 로컬라이즈드 비디오 클립처럼), 그림은 원본의 텍스처 이름 그대로. 확인: `grep -n "fn switch_localized_gltf" crates/bsengine-gltf/src/plugin.rs`. 2026-11-12 **씬 파일**도: 시작 씬·`loadScene`·스트리밍 레벨이 읽을 때 현재 로캘의 대체 파일을 읽음(Godot이 씬도 리소스로 리맵하는 것과 같음) — 씬의 이름은 여전히 원본이라 `LoadedScenes`·`StreamedScene` 앵커·언로드는 원본 경로로 동작, 대체 씬의 라이트맵은 그 씬 자신의 베이크. 이미 들어와 있는 씬은 로캘이 바뀌어도 다시 읽지 않음(다시 불러올지는 게임이 정함, Godot과 같음). 시작 씬이 대체 파일이면 런타임의 에디터 도구가 저장·리로드·베이크하는 경로도 그 파일(원본을 다른 언어 레벨로 덮어쓰지 않게). 대체 씬이 참조하는 에셋은 cook이 따라가 패키징됨. 확인: `grep -n "fn localized_scene_file" crates/bsengine-runtime/src/scene_systems.rs`. (2026-10-12 위젯별 끄기 닫힘: 위젯 setter의 `opts.autoTranslate` = `inherit`/`always`/`disabled`(또는 `true`/`false`) — Godot 4.3 `auto_translate_mode`와 같은 세 상태, `inherit`은 가장 가까운 컨테이너를 따르고 루트는 번역; `UiState.translate_modes` 사이드 테이블. 같은 작업에서 라벨·버튼·패널·입력·진행바 setter가 `opts.parent`/`opts.fill`을 **버리던** 결함을 고침 — 스크립트에서 컨테이너에 넣을 수 있는 게 컨테이너와 이미지뿐이었음.) 확인: `grep -n "pub fn tr\|pub fn plural_category" crates/bsengine-core/src/localization.rs` | 셋 다 |
| AI | ~~비헤이비어 트리~~ 닫힘(런타임·스크립트·디버거) | `behaviou?r_?tree\|blackboard` → 2(둘 다 "블랙보드"라는 비유 주석) → 2026-09-30 사용자 결정 "에셋 + Rust 실행기": `bsengine_core::behavior_tree`(`.bt.ron` 트리 에셋, `Blackboard`/`BehaviorTree` 컴포넌트, **순수 실행기** — `BtContext` 트레이트로만 세상을 봄), Unreal 표준 노드(Sequence/Selector/Parallel, 옵저버 abort Self_/LowerPriority/Both 있는 블랙보드 Condition, Cooldown/TimeLimit/Repeat/Inverter/Force*, Wait/MoveTo(`NavMeshAgent`, 엔티티 추적·acceptance)/SetValue/ClearValue). `bsengine-app::BehaviorTreePlugin`이 에셋 캐시 + `BehaviorTreeSystems`(내비 `NavAgentSystems` 전, 일시정지 중 정지). **2단계(같은 날): `Script(task)` 노드 → `Bsengine.bt.task(name, fn(self, bb, first), onAbort)`(Unreal 블루프린트 태스크식, 한 프레임 지연 — `BtScriptQueue` 요청/응답 리소스, 스크립팅 체인이 `BehaviorTreeSystems` 뒤), JS 블랙보드 `Bsengine.bt.get/set/clear/entity`, 에디터 편집 중엔 틱 안 함. 3단계: 디버거 — `BehaviorTree.active_path`(실행 중 분기, 노드마다 키·태스크·시간이 붙은 라벨)를 Inspector가 반영으로 보여주고, MCP `get_entity`가 `components`(전용 필드 없는 반영 컴포넌트 전부, 타입 경로 → RON)로 트리와 블랙보드를 읽음 — `set_reflected_component`의 읽기 짝. 2026-11-01 **핫 리로드**: 에셋 워처가 `assets/` 아래 바뀐 파일마다(확장자 무관, `.meta`·삭제 제외) `bsengine_asset::AssetFileChanged`(엔진 형식 경로)를 보내고 — `bevy_asset`이 안 읽는 캐시들(`pak_source::read_to_string`)이 받을 통지 — `LoadedBehaviorTrees`가 가진 경로면 다시 읽어 그 트리를 쓰는 엔티티를 다음 틱에 루트부터 재시작(실행 중이던 것은 abort, 블랙보드는 유지). 파싱이 안 되는 편집은 마지막 정상 트리를 유지(경고), 꺼진 트리는 다시 켤 때 새 파일로. 2026-11-02 **서브트리**: `Subtree(path: "assets/ai/patrol.bt.ron")`(Unreal Run Behavior·Unity Behavior Run Subgraph·LimboAI `BTSubtree` — 셋 다 정적 기본) — 그 트리를 이 자리에서 같은 블랙보드로 돌리고 루트 상태를 그대로 보고, 로드 때 인라인(`inline_subtrees`, 중첩 포함), 없는 파일·순환·깊이 16 초과는 트리 전체 로드 실패(구멍 난 트리를 돌리지 않음), 디버거 경로에 `Subtree(path)`가 보임, 서브트리 파일을 고치면 그걸 쓰는 트리들이 핫 리로드(경로는 구분자 무관 비교), 패키징은 `.bt.ron`이 RON이라 쿡이 이미 따라감(테스트로 고정). 2026-11-02 **서비스**: `Service(service: "scan", interval: 0.5, child: ...)` 데코레이터(LimboAI `BTService` 형태, Unreal 서비스의 의미) — 분기가 시작될 때(`first`) 그리고 실행 중 `interval`초마다 `Bsengine.bt.service(name, fn(self, bb, first), onStop)`를 호출, 분기가 끝나거나 위에서 abort되면 `onStop`(Unreal `OnCeaseRelevant`) 한 번; 응답을 기다리지 않음(반환값 무시, 블랙보드 쓰기는 다음 틱에), 등록 안 된 서비스는 로그만. 남은 차이: Unreal의 `RandomDeviation`·내장 서비스(DefaultFocus·RunEQS)와 컴포지트/태스크에 붙이는 형태는 없음(데코레이터 하나로 같은 범위). 확인: `grep -n "Kind::Service" crates/bsengine-core/src/behavior_tree.rs`, `grep -n "fn reload_changed_behavior_trees" crates/bsengine-app/src/behavior_tree.rs`, `grep -n "pub struct BtRuntime" crates/bsengine-core/src/behavior_tree.rs` | Unreal 기본, Unity·Godot은 에셋/플러그인 |
| 운영 | ~~크래시 핸들러·리포트~~ 닫힘(패닉·네이티브) | `panic::set_hook\|minidump\|crash_?report` → 0 → 2026-09-30 `bsengine_core::crash`: 사용자별 디렉터리(Windows `%LOCALAPPDATA%\<프로젝트>`, macOS `~/Library/Application Support`, Linux XDG; `BSENGINE_USER_DIR`로 덮어씀)에 `logs/game.log`(+`game-prev.log`, Unity Player-prev식) 파일 로그, 패닉 훅이 `crashes/crash-<UTC>-<pid>.txt`(메시지·위치·스레드·강제 백트레이스·로그 끝 200줄, 최신 20개 유지). 러너 `build_windowed_app`이 매니페스트 직후·`new_app()` 전에 설치. 그 전엔 **로그 파일 자체가 없었음**(stderr만). 2026-10-07 **네이티브 크래시**: `bsengine_core::native_crash` -- UnityCrashHandler·CrashReportClient·Crashpad처럼 게임이 시작할 때 자기 실행 파일을 `--crash-monitor`로 하나 더 띄우고(minidumper IPC), `crash-handler`의 시그널/SEH 핸들러는 예외 코드만 보내고 덤프를 요청. 감시 프로세스가 `crashes/crash-<UTC>-<게임 pid>.dmp`(미니덤프)와 같은 이름의 `.txt`(예외 이름 `EXCEPTION_ACCESS_VIOLATION`/`SIGSEGV`/`EXC_BAD_ACCESS`, 덤프 이름, 로그 끝 200줄)를 쓰고, 게임이 끝나면(정상 종료 포함) 같이 종료. 덤프를 밖에서 쓰는 이유: 죽은 프로세스의 힙은 못 믿고, Linux는 자기 스레드를 ptrace 못 함(`set_ptracer`로 감시 프로세스 허용). 감시 프로세스를 못 띄우면 경고만, 게임은 패닉 리포트만으로 계속. `--force-crash`(Unity `Utils.ForceCrash`·Unreal `debug crash` 격)로 빌드가 덤프를 남기는지 확인. `.dmp`도 최신 20개만 유지. ~~세이브 파일은 여전히 cwd(별도 과제)~~ → 2026-11-01 닫힘: `Bsengine.save/load` 경로는 같은 사용자별 디렉터리의 `saves/` 기준(`bsengine_core::SaveDir` — Unity `persistentDataPath`·Godot `user://`·Unreal `Saved/SaveGames`; 하위 폴더는 Unreal식, 루트면 `save("logs/game.log")`가 로그를 덮으므로), 밖으로 나가는 경로는 거부, `--test` 리플레이는 앱마다 빈 임시 디렉터리(이전 실행의 세이브를 읽지 않게), 세이브 디렉터리가 없는 앱은 경고 후 거부 — 작업 디렉터리로 떨어지지 않음. **웹 세이브 2026-11-04**: 브라우저는 `SaveDir` 대신 `bsengine_core::SaveStore`(메모리 사본, 경로 검사·정규화는 `SaveDir::resolve`와 같음) — 페이지가 앱을 만들기 전에 IndexedDB(`bsengine-saves/<프로젝트 이름>`, 게임마다 DB 하나 — 같은 오리진의 두 게임이 서로의 세이브를 읽지 않게, Godot의 `app_userdata/<이름>`과 같은 분리)를 통째로 읽어 채우고, 스크립트의 save는 메모리를 즉시 바꾸며, 프레임 끝 시스템(`web_saves::flush`)이 그 프레임에 쓴 파일을 파일마다 한 번(최신 내용) 한 트랜잭션으로 되씀 — Unity WebGL·Godot 웹이 쓰는 Emscripten IDBFS와 같은 방식(IndexedDB는 비동기, 스크립트 save·load는 동기). 텍스트는 세이브 파일과 바이트 동일(`world_to_json`). IndexedDB를 못 여는 페이지(일부 사생활 보호 창)는 경고 후 페이지가 열려 있는 동안만 유지. CI: mini-arena 브라우저 스모크가 `--expect-save checkpoint.json` — IndexedDB에 세이브 파일 텍스트로 있는지, 새로 고침 뒤 `web saves: N restored`(N > 0). 확인: `grep -n "pub struct SaveDir" crates/bsengine-core/src/save_dir.rs`. 확인: `grep -n "pub fn init_for_project" crates/bsengine-core/src/crash.rs`, `grep -n "pub fn attach" crates/bsengine-core/src/native_crash.rs` | 셋 다 |
| 플랫폼 | ~~웹~~ 닫힘 · ~~모바일~~ 닫힘(iOS는 시뮬레이터까지 검증) | `wasm32\|target_os = "android"\|target_os = "ios"` → 0 → 2026-10-02 사용자 결정: **웹부터, 스크립팅 백엔드 분리**(V8/deno_core는 wasm 타깃 없음 → 네이티브는 V8, 브라우저는 페이지의 JS 엔진). 1단계: 스크립팅·런타임을 뺀 엔진 전체가 `wasm32-unknown-unknown`으로 컴파일 -- getrandom 0.2/0.3·uuid를 브라우저 난수로(`bsengine-core`의 wasm 의존성 + `.cargo/config.toml` cfg), 파일 워처(notify)·에디터·MCP는 네이티브 전용, kira는 바이트에서 디코드, wgpu는 `naga-ir`+naga `wgsl-in`(커스텀 셰이더 검증). CI가 우분투에서 크레이트별 `cargo check --target wasm32-unknown-unknown`. 2단계: **스크립팅 백엔드 분리** -- `#[script_op]`(새 `bsengine-scripting-macros`)가 op 하나를 네이티브에선 `#[deno_core::op2]`로, wasm에선 일반 함수 + 같은 이름 모듈의 `register(ops)`로 바꿈(브라우저 JS 함수 `(...a) => f(a)`가 deno처럼 변환: ToNumber·ToUint32·ToBoolean, 문자열 아니면 `""`, `#[serde]`는 serde-wasm-bindgen에 None→`null`). op 목록은 `with_every_op!` 하나에서 deno 확장과 `register_ops`를 모두 만듦. 브라우저 `ScriptRuntime`은 전역 간접 eval(`var`가 전역에)·`String()` 변환·예외는 `toString()`, `Deno.core.ops`를 등록 객체로. CI가 Node에서 wasm-bindgen-test로 실제 실행(`tests/browser_runtime.rs`). 3단계(2026-10-02): **게임이 브라우저에서 돈다** -- `scripts/build_web.sh <project>`가 Godot·Unity 웹 익스포트와 같은 세 부분을 만듦: `index.html`(페이지, `--package --mode web`이 씀), `game.pak`(매니페스트 포함), `pkg/`(런타임 wasm + wasm-bindgen 글루). 런타임 wasm 진입점(`bsengine-runtime/src/web.rs`)이 `?pak=`(기본 `game.pak`)을 fetch → pak 소스 설치 → 데스크톱과 같은 `build_player_app` → winit `spawn_app`으로 캔버스에. 웹에서 막혔던 것: 디바이스가 future로 와서 `FirstFrameGate`(`bsengine-window`)가 첫 프레임을 디바이스 도착까지 미룸(늦게 오면 `Added<…>` 시스템이 기회를 놓침), `Instant`은 `bsengine_core::clock`(web-time), WebGPU 캔버스엔 sRGB 포맷이 없어 sRGB 뷰로 그림(`srgb_view_of`), Tint가 비균일 흐름의 `textureSampleCompare`를 거부해 `…Level`로, wgpu 22가 보내는 폐지된 한도 `maxInterStageShaderComponents`를 JS에서 제거, 오디오는 첫 입력에 AudioContext 재개(Unity·Godot 웹과 같음). CI(우분투)가 cube-evader를 빌드해 헤드리스 Chrome + SwiftShader WebGPU로 `scripts/web_smoke.mjs` 실행 -- 프레임·드로 콜과 콘솔/WebGPU 경고(Chrome은 셰이더 거부를 경고로 냄)로 판정. 남음: 모바일. 2026-11-13 모바일 1단계 -- **스크립트 엔진**(사용자 결정: QuickJS): rusty_v8(v149.4.0)은 Android·iOS 라이브러리를 배포하지 않고(빌드 스크립트의 Android 소스 빌드는 Linux 호스트 전용, iOS 분기 없음), iOS는 앱 자체 JIT 금지 → `rquickjs` 0.14로 세 번째 백엔드. `bsengine-scripting`의 build.rs가 Android·iOS 또는 `quickjs` 기능일 때 `cfg(bsengine_quickjs)`를 켜고, `#[script_op]`가 `rquickjs` 함수 바인딩을 생성(`#[serde]`는 JSON 경유). 기본 데스크톱은 그대로 V8, `--features quickjs`면 데스크톱도 QuickJS(시작 로그 `Scripts: QuickJS`). `ops.rs`의 엔진 패리티 테스트가 V8 빌드와 QuickJS 빌드에서 같은 기대값으로 돌며 -- 그 과정에서 `deno_core` 0.404의 실제 변환이 위 2단계 설명(ToNumber·ToUint32·ToBoolean)과 다름을 측정: 숫자 자리엔 Number·BigInt만(문자열·null·undefined·객체는 `TypeError: expected f32`), `bool`은 `true`만 true, u32는 int32/uint32 값이면 래핑·그 외는 `trunc() as u64` 포화. QuickJS는 측정한 규칙을 따르고, 브라우저 백엔드도 2026-11-13 같은 규칙으로 맞춤(`src/parity_cases.rs` 표 하나를 네이티브 패리티 테스트와 `tests/browser_runtime.rs`가 함께 `include!` -- 웹에서 숫자 자리에 `"2.5"`를 넘기던 스크립트는 이제 V8처럼 `TypeError`). CI가 세 OS에서 QuickJS 스위트, 우분투에서 모든 리플레이를 QuickJS 런타임으로. 릴리스 실측: 프레임당 `run_scripts` tilt-run V8 120 µs → QuickJS 145 µs, cutscene-demo 74 → 94 µs, scale-level 1.3~1.6 ms 양쪽 편차 안; 런타임 바이너리 117 → 74 MB. 2026-11-14 모바일 2단계 -- **Android 빌드**: `scripts/build_android.sh <project> [out] [--debug] [--abi arm64-v8a|x86_64|x86]`가 NativeActivity APK를 만듦(Java 없음, Gradle 없음 -- aapt2·zipalign·apksigner, 디버그 키 서명). 런타임 크레이트는 lib + 한 줄 `main.rs`로 나뉘어 `cargo rustc --crate-type cdylib`이 .so를 만들고, `src/android.rs`의 `android_main`이 APK의 `assets/game.pak`(새 `--mode android`: 매니페스트를 아카이브 안에)을 읽어 웹과 같은 `build_player_app`을 실행. QuickJS 바인딩은 `rquickjs` `bindgen`으로 타깃별 생성(libclang 필요), 로그는 logcat(`adb logcat -s bsengine`), 세이브·로그·크래시 리포트는 앱 내부 저장소(`BSENGINE_USER_DIR` = `internal_data_path`), 네이티브 크래시 감시기(crash-handler의 `pthread_create` 가로채기가 dlopen된 라이브러리에서 첫 스레드를 중단시킴)와 에디터 오버레이는 모바일에서 제외, .so는 16 KB 페이지 정렬. 렌더러: 창 하나엔 생산자 API 하나라 Android는 Vulkan만 → GL만 순서로 인스턴스를 따로 만듦(둘 다 켜면 EGL_BAD_ALLOC), 표면 크기 한도는 어댑터 값(`using_resolution`, 세로 휴대폰 2280 > 기본 2048), sRGB 뷰는 `SURFACE_VIEW_FORMATS`가 있을 때만. 확인: android-35 x86_64 에뮬레이터(Vulkan, `-gpu host`)에서 cube-evader·mini-arena가 그려지고 QuickJS 스크립트가 돎(스크린샷). CI 우분투가 arm64 APK를 만들고 내용·진입 심볼·16 KB 정렬을 검사. 2026-11-16 모바일 3단계 -- **터치 입력**: 세 엔진이 수렴하는 두 가지만 엔진에 -- 손가락별 상태(`bsengine_input::Touches`: id·위치·누른 곳·프레임 델타·phase `began/moved/stationary/ended/canceled`, 뗀 손가락은 한 프레임 남음 -- Unity `Input.touches`, Godot `InputEventScreenTouch/Drag`, Unreal 손가락 인덱스 이벤트)와 **첫 손가락 = 마우스**(왼쪽 버튼 + 커서; 기본 켬, `[input] emulate_mouse_from_touch = false`로 끔 -- Unity `simulateMouseWithTouches`, Godot `emulate_mouse_from_touch`; 덕분에 게임 UI 버튼·`Mouse:Left` 바인딩·`isMouseDown`이 그대로 터치로 동작, 휴대폰 브라우저 빌드도 같음). 러너가 버리던 winit `WindowEvent::Touch`를 `TouchInput` 메시지로 전달. 스크립트 `Bsengine.getTouches()` → `[{id, x, y, dx, dy, startX, startY, phase}]`(V8·QuickJS·브라우저). 테스트 프로토콜·MCP `touch`/`test_touch` 명령이 같은 메시지를 써서 리플레이가 휴대폰과 같은 경로를 탐. 가상 조이스틱은 엔진마다 갈려(Unreal 내장, Unity 컴포넌트, Godot 없음) 게임 몫: mini-arena가 어디서든 끌면 걷는 떠 있는 스틱 + 탭 공격·탭 재시작을 스크립트로 갖추고, 그 조작을 `touch-playthrough` 리플레이가 CI에서 검증. 확인: `grep -n "pub struct Touches" crates/bsengine-input/src/touch.rs`. 2026-11-16 모바일 4단계 -- **안전 영역**: `bsengine_core::SafeArea`(상태 표시줄·내비게이션 바·카메라 컷아웃이 가린 네 변의 픽셀) -- Android는 창이 생길 때와 크기가 바뀔 때마다(회전 포함) Java `WindowInsets`를 JNI로 읽음(시스템 바 인셋과 API 28+ 컷아웃 안전 인셋 중 큰 값; winit은 Android의 인셋 알림을 버리고 `content_rect`는 엣지 투 엣지 창 전체라 쓸 수 없음; 뷰가 붙기 전엔 null이라 받을 때까지 프레임마다 재시도), 데스크톱·웹은 0. 스크립트 `Bsengine.getSafeArea()` → `{x, y, width, height}`(Unity `Screen.safeArea` 모양). HUD 줄은 항상 안전 영역 안에. 앵커 루트 위젯은 기본으로 안전 영역 기준(사용자 결정; `[ui] safe_area = false`로 끔) -- Unity·Godot는 값만 주고 Unreal은 `SafeZone` 위젯 안에서만 적용하므로 참조 엔진과 다른 선택이지만, 데스크톱 인셋이 0이라 기존 게임은 그대로이고 모바일에서 아무것도 안 한 게임의 UI가 가려지지 않음. 확인: android-35 에뮬레이터에서 세로 top 128·bottom 63, 가로 회전 시 같은 프로세스에서 left 128·top 63·bottom 63으로 다시 읽고 HUD가 그 안으로 이동(스크린샷). `grep -n "pub struct SafeArea" crates/bsengine-core/src/safe_area.rs`. 2026-11-16 모바일 5단계 -- **뒤로 가기 버튼**: Android의 Back은 winit이 논리 키 `BrowserBack`(물리 키 없음)으로 올리는데, 엔진이 물리 키만 봐서 `Unknown`으로 버렸고 winit은 그 키를 이미 "처리됨"으로 시스템에 돌려줘 활동도 끝나지 않아 **Back이 아무 일도 하지 않았음**. 이제 `KeyCode::Escape`로 전달(`bsengine_input::convert::convert_key_code_with_back`; Unity는 Back을 `KeyCode.Escape`로 보고하고 Godot의 `ui_cancel`이 go-back 요청과 한 몸이라 둘 다 "취소·메뉴" 키로 수렴) -- Escape로 일시정지 메뉴를 여는 게임은 고치지 않아도 Back으로 열고 닫음. 창 계층이 Android에서만 이 변환을 씀(데스크톱 키보드의 "Browser Back" 미디어 키가 게임을 일시정지시키지 않게). 알려진 한계: 시스템에 항상 "처리됨"으로 답하므로 게임이 Back을 무시하면 Back으로는 앱을 나갈 수 없음(홈 버튼은 됨) -- Unity도 같은 틀. 확인: android-35 에뮬레이터에서 `adb shell input keyevent KEYCODE_BACK`가 mini-arena 일시정지 메뉴를 열고 두 번째가 닫음; 변환을 되돌린 APK는 같은 키에 반응 없음. 2026-11-17 모바일 6단계 -- **UI 크기(스케일)**: UI 전체가 1:1 물리 픽셀이라 1080×2400 폰에서 HUD 글자(20 px)가 화면 폭의 1/54였음. `[ui] scale` -- `"reference"`(기본, 사용자 결정: **모든 플랫폼 기본 켬**) / `"none"` / 숫자. reference는 `[window]` 크기를 설계 해상도로 삼아 **창의 짧은 변 ÷ 설계의 짧은 변**만큼 키움(1080×2400과 2400×1080 모두 ×1.5라 회전해도 같음; 데스크톱에선 창 크기를 따라 커지고 줄어듦). 참조 엔진 셋 다 모바일 게임 UI는 기준 해상도 기준으로 수렴하고(Unity Canvas Scaler "Scale With Screen Size", Godot `canvas_items` 스트레치+기준 크기, Unreal DPI 커브의 짧은 변 ÷ 1080) DPI 기준(Unity Constant Physical Size)은 거의 안 씀 -- 1280×720으로 짠 UI를 density(×2.6)로 키우면 가로 폰(411 dp 높이)에서 화면 밖으로 넘치기 때문. 기본값은 참조 엔진(Unity·Godot는 안 키움, Unreal은 키움)과 갈리는데 Unreal을 따름. 구현: egui `pixels_per_point` = 배율, 위젯 좌표·크기·오프셋은 **UI 단위**(픽셀÷배율), `UiState::layout`이 픽셀 창 크기를 받아 UI 단위 사각형을 돌려주고 안전 영역 여백(픽셀)·HUD 여백도 같은 단위로 환산, 커서(휠 스크롤 포함)는 픽셀→UI 단위. 배율은 서피스 크기에서 매 프레임 계산(`ScreenSize`는 첫 `Resized` 전까지 논리 크기라 틀림), 에디터는 항상 1. 스크립트 `Bsengine.getUiScale()`·`getUiSize()`(창÷배율); `getScreenSize`·`getMousePos`·`getSafeArea`는 픽셀 그대로. 잘못된 값은 시작·패키징에서 오류. mini-arena 일시정지 메뉴는 절대 좌표(x=490, 폭 300)라 세로 폰(폭 720 단위)에서 오른쪽이 잘려 `center` 앵커로 바꿈 -- 설계 해상도에선 좌표가 같음. 확인: android-35 에뮬레이터에서 세로 ×1.5로 HUD·메뉴가 커지고, 실제 탭이 커진 Resume 버튼을 눌러 닫히며, 가로 회전에서도 메뉴가 안전 영역 가운데. `grep -n "pub struct UiScale" crates/bsengine-core/src/ui_scale.rs`. 2026-11-18 모바일 7단계 -- **백그라운드에서 돌아오기**: 홈 버튼 등으로 앱이 화면을 떠나면 Android는 활동의 네이티브 창을 파괴하고, 돌아올 때 새 창을 줌(winit `suspended`/`resumed`). 엔진은 둘 다 무시해서 **돌아온 게임이 검은 화면으로 멈춰 있었음**(오류 로그도 없음; android-35 에뮬레이터에서 재현). 이제 러너가 `suspended` 안에서 동기적으로 서피스를 놓고(`bsengine_core::AppLifecycleHooks` 훅 -- 메시지는 다음 프레임에야 읽히는데 Android는 콜백이 반환되자마자 창을 회수), `resumed`에서 같은 인스턴스·디바이스로 서피스만 다시 만듦(`WgpuSurface::suspend_window`/`resume_window`; 디바이스·파이프라인·메시·텍스처는 유지 -- Unity·Unreal·Godot의 Android 플레이어가 `surfaceDestroyed`/`surfaceCreated`에서 하는 것과 같음). 크기가 바뀌어 돌아오면(백그라운드에서 회전) 화면 크기 타깃을 함께 재생성. 백그라운드 동안은 프레임을 돌리지 않고(세 엔진 모두 일시정지), 돌아온 첫 프레임의 델타에 백그라운드 시간을 넣지 않음(`Time::resume_after_pause` -- 넣으면 타이머·트윈이 한 프레임에 부재 시간만큼 점프). 데스크톱 창 시스템은 앱을 suspend하지 않으므로 런타임 `--suspend-after N`이 같은 두 콜백을 호출하고, `window_smoke.rs`가 세 OS CI에서 서피스 2개·복귀 뒤 모든 프레임 present를 검사(해제를 빼고 두 번째 서피스를 만들면 Vulkan 창에서 프로세스가 죽는 것을 로컬에서 확인). 확인: 에뮬레이터에서 홈 → 복귀 후 다시 그림(수정 전 APK는 검은 화면), 3회 왕복, 가로로 돌아온 경우, 30초 넘게 백그라운드에 둬도 적에게 죽지 않음(프레임 정지). `grep -n "pub struct AppLifecycleHooks" crates/bsengine-core/src/app_lifecycle.rs`. 2026-11-18 모바일 8단계 -- **백그라운드의 소리와 스크립트**: 7단계 뒤에도 백그라운드에서 소리는 계속 났고 게임은 떠난다는 걸 알 길이 없었음. 훅 리소스를 `bsengine_core::AppLifecycleHooks`로 옮겨(오디오·스크립팅은 창 크레이트에 의존하지 않음) 세 플러그인이 각자 등록: (1) **오디오** -- kira 0.12의 메인 트랙엔 일시정지가 없어, 메인 트랙에 직접 실리던 모든 것(버스 없는 소리·스트림·버스·공간 트랙)을 0 dB·효과 없는 루트 서브 트랙 아래로 옮기고 그 트랙을 일시정지(`AudioWorld::pause_all`/`resume_all`) -- 일시정지된 트랙은 하위 트랙·소리를 아예 처리하지 않아 모든 소리가 그 자리에 멈췄다가 이어짐(Unity는 모바일에서 플레이어와 함께 오디오를 멈추고, Godot·Unreal의 모바일 오디오 장치도 suspend). (2) **스크립트** -- `Bsengine.onApplicationPause(callback)`, 떠날 때 `callback(true)`·돌아올 때 `callback(false)`(Unity `OnApplicationPause(bool)`, Godot `NOTIFICATION_APPLICATION_PAUSED/RESUMED`). 프레임 밖에서 동기적으로 실행되고 콜백이 요청한 것(예: `Bsengine.save`)은 반환 전에 적용됨 -- Android는 백그라운드 앱을 예고 없이 종료할 수 있어 저장할 곳이 여기뿐. `onUpdate`·타이머는 돌지 않고 직전 프레임 명령을 다시 적용하지 않음(`notify_application_pause`, `run_scripts`의 명령 적용부를 `apply_script_commands`로 분리). 확인: 실제 오디오 장치에서 재생 중인 소리의 위치가 일시정지 동안 멈추고 재개 뒤 이어짐(일시정지 누락·루트 우회 뮤테이션 모두 실패; Windows CI엔 장치가 없어 기존 장치 테스트처럼 거기선 ignore), 스크립팅 단위 테스트(V8·QuickJS)와 `window_smoke.rs`(실제 실행 파일에서 콜백 저장이 디스크에), android-35 에뮬레이터 logcat에서 홈 → `[audio] paused` → 서피스 해제, 복귀 → `[audio] resumed`. 한계: kira가 cpal 스트림 정지를 노출하지 않아 백그라운드에서도 오디오 스트림은 무음을 계속 내보냄(배터리). `grep -n "pub fn pause_all" crates/bsengine-audio/src/world.rs`. 2026-11-18 모바일 9단계 -- **릴리스 서명·앱 ID·버전**: APK가 항상 디버그 키로 서명되고 앱 ID는 `com.bsengine.<이름>`, 버전은 1/"1.0" 고정이라 스토어에 올릴 수 없었음. `project.toml` `[android]` -- `package`·`version_code`·`version_name`·`keystore`(프로젝트 상대)·`key_alias`; 비밀번호는 프로젝트에 두지 않고 환경변수 `BSENGINE_ANDROID_KEYSTORE_PASSWORD`(·`BSENGINE_ANDROID_KEY_PASSWORD`, 기본은 앞의 값)로만 받음 -- Unity는 경로·별칭을 Player Settings에 두고 비밀번호는 세션마다 입력, Godot은 export preset + `GODOT_ANDROID_KEYSTORE_RELEASE_PASSWORD`. `--package`가 모든 모드에서 값을 검증(앱 ID 규칙·버전 코드 1~2,100,000,000·키스토어와 별칭은 함께; 오타 키는 `deny_unknown_fields`로 거부 -- 조용히 디버그 키로 서명되면 스토어는 앱을 첫 업로드 키에 묶으므로 되돌릴 수 없음), 키스토어 파일 존재는 Android 빌드에서만(보통 레포 밖이라 데스크톱 빌드가 실패하면 안 됨). `--mode android`가 `android.properties`를 쓰고 `scripts/build_android.sh`가 그것으로 매니페스트·서명: 릴리스 빌드 + 키스토어 → 릴리스 키(비밀번호 없으면 컴파일 전에 실패, `apksigner`에 `env:`로 전달), 그 밖엔 디버그 키(릴리스면 "installable, not publishable" 표시), 서명 뒤 검증하고 인증서 SHA-256 출력. 표 없는 프로젝트는 앱 ID·파일 이름·디버그 인증서가 그대로라 설치된 앱이 그대로 갱신됨. 확인: 테스트 키스토어로 서명한 APK의 인증서 DN·앱 ID·versionCode 7/versionName 1.2를 `apksigner`·`aapt2`로 확인하고 에뮬레이터에서 실행, 틀린 비밀번호는 실패·APK 없음, mini-arena 기본 빌드는 master와 같은 인증서로 기존 설치 위에 설치. `grep -n "pub struct AndroidSection" crates/bsengine-runtime/src/android_settings.rs`. 2026-11-20 10단계 **App Bundle(AAB)**: `scripts/build_android.sh --bundle`이 APK 대신 `<id>.aab`(Play가 2021-08부터 새 앱에 요구하는 형식) — Unity "Build App Bundle"·Unreal "Generate bundle (AAB)"·Godot export 형식 AAB와 같은 내보내기 옵션. aapt2 `--proto-format`으로 매니페스트·리소스 테이블을 프로토 형식으로 만들어 base 모듈(`manifest/`·`resources.pb`·`assets/`·`lib/<abi>/`)로 옮기고, bundletool(1.18.3, 버전·SHA-256 고정, `target/bundletool`에 한 번 받음; `BUNDLETOOL_JAR`로 대체)로 묶고, JDK `jarsigner`로 APK와 같은 키 규칙으로 서명(비밀번호는 `:env`) — 프로젝트 키는 Play App Signing의 업로드 키. 확인: `bundletool validate`, `build-apks`·`install-apks`로 에뮬레이터에 분할 APK(base + x86_64) 설치·실행, 릴리스 키 AAB의 인증서가 같은 키로 서명한 APK와 같고 그 앱 위에 업데이트로 설치, API 26 기기 사양에도 변형이 나옴, .so는 압축 없이 16 KB 정렬, 비밀번호 없음은 컴파일 전 실패, 틀린 비밀번호는 jarsigner 오류를 보이고 AAB 없음, 체크섬이 다르면 받은 파일 거부. 2026-11-20 13단계 **ABI 여럿**: `--abi arm64-v8a,x86_64`(쉼표 목록 — Unity "Target Architectures"·Unreal arm64/x86_64 체크·Godot 내보내기 아키텍처와 같음)가 ABI마다 엔진을 컴파일해 APK·AAB에 모두 담음(AAB면 Play가 기기마다 자기 ABI 분할만 줌); ABI는 컴파일 전에 전부 검사(오타·중복·빈 목록은 즉시 실패). 2026-11-21 14단계 **CI가 스토어 업로드 경로를 검사**: 그 전 CI는 `--debug` arm64 APK뿐이라 릴리스 서명·AAB·ABI 여럿은 손으로만 돌려 봤음. 우분투 단계 "Android release"가 실행마다 키를 만들고(암호는 무작위, 환경 변수로) 프로젝트 사본의 `[android]`에 지정한 뒤 — 암호 없으면 컴파일 전에 실패하고 아무것도 안 씀(디버그 키로 조용히 서명하지 않음), 두 ABI AAB가 bundletool `validate`를 통과하고 arm64·x86_64 기기 사양으로 자른 APK가 각자 자기 라이브러리만 가짐, AAB와 같은 빌드의 APK가 이 키의 인증서(스크립트 보고가 아니라 keytool·apksigner로 직접 읽음)를 갖고 라이브러리 아키텍처가 디렉터리 이름과 맞음을 확인. 2026-11-25 기준 **OpenGL ES 3.1**(Vulkan 없는 기기, 사용자 결정: 최소 3.1) #2085~#2089와 sRGB 단계: 모든 다운레벨 대체 경로는 `RenderCaps`(`timestamps`·`instancing`·`msaa`·`view_formats`·`realtime_gi`·`cube_arrays`)로 고르고, 데스크톱 어댑터에서 그 능력을 꺼 같은 대체 경로를 테스트(`Harness::new_with_caps`) — 깊이는 float, 셰이더는 GLSL ES로 컴파일되는지 게이트(`gles_gate`), 큐브 배열 없는 반사 프로브는 2D 배열 6면, 타깃마다 블렌드가 다른 파이프라인은 모든 백엔드에서 제거(독립 블렌드는 3.2부터), sRGB 포맷도 sRGB 뷰도 없는 서피스는 프레임을 `Rgba8UnormSrgb` 텍스처에 그린 뒤 마지막 패스가 인코딩(`srgb_encode.rs`; Bevy의 메인 텍스처 블릿·Godot 호환 렌더러의 마지막 변환과 같은 위치). 확인: android-35 에뮬레이터 GLES 3.1 번역기에서 mini-arena가 오류 없이 Vulkan과 같은 밝기로 그려짐(스크린샷 비교), `pixels_srgb_encode.rs`가 `Rgba8Unorm` 타깃의 프레임을 sRGB 타깃과 ±2로 비교. GLES 텍스처 업로드 결함(시작 뒤에 올라간 비압축 텍스처 — 나중에 추가되는 HUD 글리프 등 — 가 보이지 않음): wgpu-hal 30.0.1의 GLES 버퍼 배리어가 `PIXEL_UNPACK_BUFFER`를 바인딩한 채로 두고, `GL_EXT_buffer_storage`가 없는 기기(에뮬레이터 포함)에선 스테이징이 CPU 메모리라 업로드가 그 PBO 안의 오프셋으로 읽힘 → `patches/wgpu-hal`(배리어 뒤 바인딩 해제, `[patch.crates-io]`; 이유·제거 조건은 `patches/README.md`, 상류 gfx-rs/wgpu#11115)로 해소, 패치가 조용히 안 걸리면 `gles_gate::tests::wgpu_hal_is_the_patched_copy`가 실패. 확인: 에뮬레이터 GLES에서 mini-arena 사망 문구가 Vulkan과 같은 픽셀 열로 그려짐(패치 전엔 다섯 글자). 2026-11-25~26 **iOS**(사용자 결정: Mac·기기 없음 → 모든 빌드·실행은 CI macOS 러너, 최소 iOS 15): #2092 기기·시뮬레이터 타깃 빌드(`IPHONEOS_DEPLOYMENT_TARGET`으로 rustc·cc 최소 버전 일치, CI가 `LC_BUILD_VERSION minos 15.0` 검사), #2093 `scripts/build_ios.sh`가 `.app`(실행 파일 + `game.pak` + Info.plist, 시뮬레이터용은 ad-hoc 서명)을 만들고 CI가 iPhone 시뮬레이터에서 실행 -- winit iOS에서 찾은 것: `exit` 무시(`--frames`는 iOS에서 프로세스를 직접 끝냄), `Poll`이 `AboutToWait`를 헛돌림 → `Wait` + `about_to_wait`에서 다음 프레임 요청, `[window]` 크기가 UIWindow의 포인트 크기가 됨 → iOS에선 지정 안 함, 세이브·로그는 `Documents`(세 엔진 공통). #2094 안전 영역(winit의 안쪽 사각형 = 창 − `safeAreaInsets`, `bsengine_window::safe_insets`), 백그라운드 왕복은 M7·M8 훅 그대로 동작(winit: `WillResignActive`→`suspended`), 로그 파일, winit이 자기 루프 순서로 프레임마다 내는 경고를 기본 필터에서 제외 -- CI가 mini-arena를 설정 앱으로 보냈다 같은 프로세스로 되돌려 안전 영역(위 186·아래 102 px)·오디오 일시정지/재개·3000프레임 확인. #2096 `[ios]` 표(`bundle_id`·`version`·`build`·`team_id` -- Unity·Godot·Unreal이 묻는 네 가지, 모든 `--package`에서 Apple 규칙으로 검증). #2097 **Xcode 프로젝트 내보내기**(`build_ios.sh --xcode` -- 세 엔진의 iOS 내보내기와 같은 모양): 엔진은 기기·시뮬레이터 정적 라이브러리를 묶은 `BSEngine.xcframework`(링크할 시스템 프레임워크는 rustc `--print native-static-libs`), `main.m`은 `bsengine_ios_main()` 호출뿐, `game.pak`은 번들 리소스, 기본 앱 아이콘(1024, 알파 없음), `[ios]` 값은 빌드 설정(`PRODUCT_BUNDLE_IDENTIFIER`·`MARKETING_VERSION`·`CURRENT_PROJECT_VERSION`·`DEVELOPMENT_TEAM`); CI가 `xcodebuild`로 기기(서명 없이)·시뮬레이터 빌드 후 표 값이 Info.plist에 있는지 보고 시뮬레이터에서 실행. 검증 안 된 것: 실제 Apple GPU 드라이버, 팀 서명·TestFlight·App Store 업로드, iOS 터치(`simctl`은 탭을 넣지 못함 -- Android와 같은 winit `Touch` 경로), 실제로 들리는 소리. 2026-11-20 11단계 **ASTC 4x4**: 폰 GPU(BC 없음)에서 압축 텍스처가 ASTC로, `--mode android`가 미리 압축 — 아래 "ASTC 4x4" 절. (ETC2는 Vulkan 기기가 모두 ASTC를 가져 불필요) (아카이브 빌드의 identity 인덱스는 2026-10-08 해소: pak/single/web이 각 에셋의 `.meta`를 싣고 런타임이 `identity::scan_archive`로 인덱스를 만듦 -- 그 전엔 씬의 GUID 참조가 전부 경로로만 풀리며 "identity is stale" 경고.) 확인: `grep -n "wasm32\|web_smoke" .github/workflows/ci.yml` | 셋 다(콘솔은 셋 다 별도 SDK) |
| 렌더링 | ~~D3D12 셰이더 컴파일러(DXC)~~ 닫힘 | 이 표에 없던 격차 — 2026-10-24 Windows CI 시간 조사에서: wgpu 기본값 FXC(셰이더 모델 5.1)는 GI 트레이서의 BVH 스택에서 느림 — 데스크톱 GPU에서 9.1 s(DXC 1.4 s), 소프트웨어 D3D12(WARP)에서 렌더러 하나당 파이프라인 3.8 s(DXC 1.9 s), GI 테스트 전체 801 s → 496 s. `bsengine_bake::shader_compiler`: 엔진의 모든 인스턴스가 DXC로. 2026-10-26부터 wgpu 30의 `static-dxc`로 **실행 파일에 정적 링크**(`mach-dxcompiler`, 빌드 스크립트가 체크섬 고정·불변 릴리스만 받음) — DLL을 찾지도 싣지도 않고, single 빌드도 DXC(이전: loose·pak만 SDK의 `dxcompiler.dll`+`dxil.dll`을 옆에 실었고 single은 FXC). 비용: 실행 파일 +22.6 MB(두 DLL은 15.8 MB), 깨끗한 빌드에 네트워크; 셰이더 속도는 SDK DXC와 같음(WARP 57.1 ms 둘 다). Windows ARM64·GNU는 정적 DXC가 없어 FXC(`STATIC_DXC`). `WGPU_DX12_COMPILER`·`WGPU_BACKEND`로 덮어씀. FXC 폴백도 테스트로 유지(`fxc_fallback` 렌더러 전체, `the_update_compiles_for_d3d12` GI). 판별: wgpu는 DXC일 때만 셰이더 모델 6(SUBGROUP·SHADER_INT64)을 제공 — `dx12_compiler` 테스트가 그것으로 컴파일러를 봄(이제 건너뛰지 않음) | Unity·Unreal: DXC로 오프라인 컴파일해 바이트코드를 실음 · Godot 4: 런타임에 DXIL을 만들고 서명용 `dxil.dll`을 실음 — 셋 다 D3D12에서 FXC를 안 씀 |
| 렌더링 | ~~소프트 섀도(PCF)~~ 닫힘 | `soft_?shadow\|pcss\|pcf` → 0(비교 샘플러 Nearest 1탭 -- 그림자 가장자리가 섀도맵 텍셀 계단) → 2026-10-08 비교 샘플러 Linear(하드웨어 2×2 PCF) + `shadow_filtered`가 1텍셀 간격 3×3 탭 평균(≈4텍셀 텐트, URP medium·Godot 기본 PCF), 하드는 텍셀 중심으로 스냅해 예전과 같음. `[render] soft_shadows = true`(기본, 세 엔진 모두 기본 소프트) → `ShadowSettings::soft` → 카메라 유니폼의 기존 패딩 워드 `shadow_filter`(다른 WGSL 사본 레이아웃 불변). 프로브 캡처는 하드 유지. 확인: `grep -n "fn shadow_filtered" crates/bsengine-rhi-wgpu/src/surface.rs` | 셋 다 |
| 렌더링 | ~~GPU 파티클~~ 닫힘 | `gpu_?particle\|particle.*compute` → 0(2026-10-08 확인; CPU 시뮬레이션만) → 2026-10-09 이미터별 `ParticleEmitter::simulation = Cpu|Gpu`(Niagara sim target·Unity Shuriken/VFX Graph·Godot CPU/GPUParticles처럼, 기본 CPU). GPU 이미터는 CPU tick이 생성 수만 같은 rate·burst·carry 규칙으로 `gpu_step`에 기록하고, 렌더러(`bsengine_rhi_wgpu::gpu_particles`)가 이미터별 링 버퍼 (`max_particles` 슬롯, 기본 1만, 20만 검증)에 컴퓨트로 생성·적분·노화 -- 인스턴스 버퍼가 `ParticleInstance` 레이아웃이라 기존 파티클 파이프라인이 그대로 그림, 죽은 슬롯은 크기 0 쿼드, 가득 차면 가장 오래된 것부터 교체(Godot `amount`와 같음). 같은 tick은 한 번만 스텝, 사라진/CPU로 돌아간 이미터는 버퍼 해제. 2026-10-12 **깊이 버퍼 충돌**: `ParticleEmitter::collision = SceneDepth`(Niagara "Scene Depth"·VFX Graph "Collide with Depth Buffer"; Godot GPU 파티클은 깊이 버퍼가 아니라 전용 충돌 노드라 그쪽은 없음) + `collision_bounce`·`collision_friction`. 스텝이 프레임보다 먼저 돌므로 **직전 프레임**의 깊이와 그 프레임이 래스터한 행렬(지터 포함)로 투영 — 두 엔진과 같은 1프레임 지연. 법선은 이웃 텍셀 중 가까운 쪽으로 깊이에서 복원(실루엣 넘어 다른 면을 쓰지 않음), 두께는 이번 스텝 이동량+여유(그보다 깊으면 앞의 다른 물체 뒤에 있는 것이라 끌어올리지 않음). 화면 밖·가려진 곳·원평면은 충돌 없음, 리사이즈 직후엔 깊이를 안 씀. CPU 이미터는 무시. 확인: `grep -n "fn collide" crates/bsengine-rhi-wgpu/src/gpu_particles.rs` | 셋 다(VFX Graph·Niagara GPU·GPUParticles3D) |
| 게임플레이 | ~~카메라 스프링 암~~ 닫힘 | `spring_?arm\|camera_?rig\|virtual_?camera` → 0(2026-10-08; `Follow`는 위치 추종만, 충돌 없음) → 2026-10-09 `bsengine_physics::SpringArm`(Unreal SpringArm·Godot SpringArm3D): 피벗 엔티티의 로컬 +Z로 자식을 `length`(기본 3m) 뒤에 두고, 피벗에서 그쪽으로 반지름 `probe_radius`(기본 0.12, Unreal ProbeSize; 0이면 레이) 구를 스윕해 맞으면 `margin`(Godot 0.01) 앞까지 당김(`PhysicsWorld::cast_sphere_excluding`). 피벗과 그 조상(캐릭터)의 바디는 장애물에서 제외(Unreal이 소유 액터 무시). 자식은 위치만 설정, 회전 유지. 피벗의 월드 자세는 Parent 체인의 **현재** Transform으로 계산하고 PostUpdate에서 전파 **전**에 실행 -- 카메라가 같은 프레임의 암 끝에 그려짐. `current_length`로 실제 길이 노출(Godot `get_hit_length`). 2026-10-12 **랙**: `lag_speed`·`rotation_lag_speed`·`lag_max_distance`(Unreal `CameraLagSpeed`·`CameraRotationLagSpeed`·`CameraLagMaxDistance`, 0=끔; Godot SpringArm3D엔 없음, Unity는 Cinemachine 댐핑) — 프레임마다 `speed*dt`만큼 간격을 좁힘, 첫 프레임은 피벗 위치에서 시작, 텔레포트는 최대 거리로 끌려옴. 충돌 스윕은 **지금의 피벗**에서 랙된 끝점으로(Unreal과 같이 당겨 들어오는 건 랙 없음 — 벽 안에 카메라가 남지 않음). 회전 랙은 자식의 작성된 회전(기울기)을 보존한 채 덧씌우고, 랙을 끄면 덧씌운 회전을 되돌림. 확인: `grep -n "pub struct SpringArm" crates/bsengine-physics/src/spring_arm.rs` | Unreal SpringArm·Godot SpringArm3D·Unity Cinemachine(공식 패키지) |
| 콘텐츠 | ~~비디오 재생~~ 닫힘 (Windows·macOS·Linux·웹) | `video_?player\|video_?playback` → 0(2026-10-08) → 2026-10-10 사용자 결정: **플랫폼 디코더**(Unity VideoPlayer·Unreal Media Framework처럼 OS가 디코드, H.264/AAC MP4) + 오디오 함께. `bsengine_core::VideoPlayer`(path·texture 이름·playing(playOnAwake처럼 기본 켬)·looping·volume·bus, status/time은 런타임 기록) → `bsengine-video`: 디코더 인터페이스 `VideoDecoder`(RGBA 프레임·f32 오디오, 두 스트림을 표시 시각 순으로) + Windows Media Foundation Source Reader 백엔드(비디오 처리로 RGB32, 오디오 Float). `VideoPlugin`이 비디오마다 디코드 스레드(채널 백프레셔, 루프는 스레드가 되감고 pts에 오프셋), 소리는 `bsengine_audio::stream::AudioStream`(kira 커스텀 Sound, 선형 리샘플링)으로 믹서 버스에, **재생된 샘플 수가 클록** -- 그림은 소리가 그 시각에 도달하면 표시(세 엔진 모두 오디오 동기), 장치가 없으면 게임 시계. 프레임은 `VideoFrames` → 렌더러가 그 이름의 텍스처에 제자리 쓰기(`GpuTextureRegistry::update_pixels`, 새 텍스처·밉 없음) → 그 이름을 쓰는 머티리얼·UI 이미지가 그대로 표시. pak 빌드는 영상을 임시 파일로 꺼내 OS 디코더에. 2026-10-11 macOS: AVFoundation `AVAssetReader`(BGRA 픽셀 버퍼·float32 인터리브 LPCM, 오디오 형식은 첫 샘플 버퍼의 포맷 설명에서, 되감기는 리더 재생성) -- 같은 디코드·재생 테스트가 macOS CI에서 실행. 2026-10-12 Linux: GStreamer(사용자 결정: **옵트인 기능** `bsengine-video/gstreamer`, 런타임 `video-gstreamer` -- 빌드에 GStreamer 개발 라이브러리 필요, 없으면 "디코더 없음"): Discoverer로 스트림 확인 후 `uridecodebin` → RGBA·F32LE appsink(비동기화 풀), 되감기는 flush seek. CI 우분투가 GStreamer 설치 후 같은 테스트를 기능 켜고 실행. 2026-10-12 웹: 브라우저의 `<video>` 요소(Unity WebGL처럼) -- 요소가 디코드·소리 재생·동기화, `currentTime`이 시계, 새 그림은 2D 캔버스에 그려 `getImageData`로 RGBA → 같은 이름 텍스처. pak 빌드는 Blob URL, 소리 자동재생이 거부되면 음소거로 시작해 첫 입력에 해제, 루프 횟수를 세어 `time`이 네이티브처럼 계속 증가. 웹에선 `bus` 무효(요소가 페이지 출력으로 직접). CI 우분투가 Chrome+chromedriver로 실제 브라우저 테스트. 남음: 없음(모바일 플랫폼 자체가 미지원)(지금은 "디코더 없음" 상태로 실패, 패닉 없음). 확인: `grep -n "impl VideoDecoder for" crates/bsengine-video/src/*.rs` | 셋 다(VideoPlayer·Media Framework·VideoStreamPlayer) |
| 렌더링 | ~~라이트 쿠키(프로젝터 텍스처)·IES 프로파일~~ 닫힘 | `light_?cookie\|ies_?profile` → 0(2026-10-08) → 2026-10-12 `SpotLight.cookie`(텍스처 경로, 빈 값=일반 원뿔): Unity 쿠키·Godot `light_projector`처럼 **컬러** 텍스처를 원뿔의 정사각형에 슬라이드 프로젝터 방향으로(라이트 뒤에서 볼 때 위=로컬 +Y) 투영, 라이트를 축으로 돌리면 그림도 돎. Godot식 아틀라스: 8레이어×256² 배열에 매 프레임 블릿(비디오 이름도 쿠키가 됨 — 제자리 갱신이라 세대 캐시 불가), 라이트 엔트리의 남는 float 두 개에 롤·레이어(960바이트 유지). 메시·터레인·프로브 캡처 셰이더 모두. 텍스처가 아직 GPU에 없으면 일반 원뿔. 같은 작업에서 **데칼 텍스처를 아무도 요청하지 않던 결함**(머티리얼이 같은 경로를 쓸 때만 보임)을 고침. 2026-10-14 **포인트 라이트 쿠키**: `PointLight::cookie` — Godot 옴니 프로젝터처럼 일반 2D 텍스처를 등장방형 파노라마로 감쌈(중앙=로컬 -Z, 위=+Y; Unity는 큐브맵 쿠키라 갈림 — 이 엔진엔 큐브맵 에셋이 없고 같은 아틀라스·바인딩 없이 들어가므로 Godot 쪽), 회전은 엔티티 회전(포인트 엔트리의 남는 float 넷에 레이어+쿼터니언 xyz), 스포트와 같은 아틀라스 8레이어를 나눠 씀, 저장·프리팹·실행취소까지 전 경로. 같은 작업에서 **실행취소가 지운 스포트 라이트를 기본 원뿔·쿠키 없이 되살리던 결함**도 고침. 2026-10-14 볼류메트릭 포그에도 스포트·포인트 쿠키 반영(포그 주입 컴퓨트가 같은 아틀라스와 같은 함수로 — 빔과 안개 속 무늬가 쿠키대로). 2026-10-14 **IES 프로파일**: 쿠키 경로에 `.ies`(HDRP처럼 IES를 쿠키로 임포트 — Unreal은 별도 IES 텍스처 슬롯이지만 셰이더가 WebGPU 샘플 텍스처 한도 16에 꽉 차 바인딩 추가가 불가). LM-63 타입 C를 파싱해 대칭(0/90/180/360)을 펼치고 최대 칸델라로 정규화(Unreal 기본·HDRP 모두) → 256×128 등장방형 파노라마(아래=천저, 중앙=C0, C는 위에서 볼 때 반시계). 포인트는 그대로 쿠키로, 스포트는 레이어 번호에 오프셋(`PROFILE_LAYER_OFFSET`)을 붙여 투영 대신 방향으로 읽음(천저=라이트 방향, C0=로컬 +Y — 아래를 향한 스포트가 같은 자리 포인트와 같은 모양). 포그에도 같은 함수로. 타입 A/B는 오류. 남은 것: 없음. 확인: `grep -n "pub cookie" crates/bsengine-core/src/light.rs` | Unity 쿠키·Unreal 라이트 함수/IES·Godot 프로젝터 ||ies_?profile` → 0(2026-10-08) | Unity 쿠키·Unreal 라이트 함수/IES·Godot 프로젝터 |
| 렌더링 | ~~스포트 라이트 그림자~~ 닫힘 | 이 표에 없던 격차 — 2026-10-12 라이트 쿠키 작업 중 `spot_shadow\|spot.*shadow` → 0으로 발견(포인트 라이트와 방향광만 그림자, 스포트는 전혀 없었음) → 2026-10-13 셰이딩되는 스포트 라이트마다 원뿔을 내려다보는 원근 깊이 맵 하나(세 엔진 공통: Unity URP 추가 라이트 아틀라스·Godot 위치 그림자 아틀라스·Unreal 라이트별 맵). 예산은 아틀라스 엔진식 고정 총량: 512²×8레이어 Depth32Float = 8 MiB(방향광 캐스케이드 16 MiB의 절반). 깊이 패스는 방향광 그림자 파이프라인·캐스터를 공유, 읽기는 같은 비교 샘플러와 같은 hard/soft(`ShadowSettings::soft`) 필터. 원근 맵이라 방향광의 상수 0.003 깊이 바이어스는 쓰지 않음(5 m에서 0.74 단위만큼 그림자를 띄움) — 여드름은 파이프라인의 래스터 바이어스(상수+기울기)가 막음. 메시·터레인·프로브 캡처 모두; 생성 시 맵을 원평면으로 지워 첫 프레임 프로브 베이크가 빈 맵(0 = 라이트 위 차폐물)에 가려지지 않음. 2026-10-13 **사각 라이트 그림자**도 같은 배열에(스포트 8레이어 뒤 4레이어, 합계 12 MiB, 바인딩 추가 없음 — 터레인이 WebGPU 샘플 텍스처 한도 16에 꽉 참): 패널 중심에서 앞쪽으로 150° 원근 맵 하나(Unity HDRP 영역광 그림자와 같은 방식, 패널 크기만큼 부드러워지지는 않고 필터만 적용). `RectLight::shadows`로 **옵트인**(기본 꺼짐, Unity API 기본 `LightShadows.None`) — 벽에 박힌 패널은 중심이 벽 뒤라 켜면 자기 빛을 전부 가림. 같은 작업에서 그림자 근평면을 거리의 1%에서 고정 5 cm로(범위 100이면 1 m 안의 캐스터가 그림자를 못 드리웠음). 2026-10-14 `SpotLight::shadows`(기본 켬 — Unreal `CastShadows`와 같고, 켠 채로 두면 #1959 이후 동작 그대로; Unity API·Godot은 기본 끔): 끄면 그 라이트의 그림자 패스(캐스터 전부 그리기)도 건너뜀, 씬 파일엔 끌 때만 `shadows: false`가 기록됨, 에디터 저장·프리팹 병합까지 전 경로. 2026-10-14 스포트 그림자는 볼류메트릭 포그에도 반영(장면 셰이더와 같은 바인딩 18~21을 포그 주입 컴퓨트에도, 하드 필터). 사각 라이트 자체도 2026-10-14부터 포그에 들어감(에어리어 라이트 행 참고). 남은 것: 없음. 확인: `grep -n "pub fn spot_shadow_view_proj" crates/bsengine-rhi-wgpu/src/spot_shadow.rs` | 셋 다 |
| 렌더링 | ~~**PBR 텍스처 맵**~~ 닫힘(노멀·ORM·이미시브, 디렉셔널 라이트맵까지) | 이 표에 없던 격차 — 2026-10-21 디렉셔널 라이트맵을 설계하다 발견: `Material`의 텍스처는 알베도 하나뿐(`texture_id`/`TexturePath`)이고 노멀·메탈릭/러프니스·오클루전·이미시브 맵이 없으며, glTF 로더도 넷 다 버림. 세 엔진 모두 기본 머티리얼에 다 있음(Unity Lit, Unreal 기본 머티리얼, Godot StandardMaterial3D). 디렉셔널 라이트맵은 셰이딩 법선이 베이크 법선과 다를 때만 차이가 나므로 노멀 맵 없이는 데칼 밑에서만 보임 → 사용자 결정: 맵 먼저. 계획: ① 정점 탄젠트 ② 노멀 맵 ③ ORM(glTF가 허용하는 R=오클루전·G=러프니스·B=메탈릭 한 장; 따로 두면 WebGPU의 단계당 텍스처 16개를 넘음 — 메시 경로가 이미 13)·이미시브 ④ 디렉셔널 라이트맵. ① 2026-10-21: `Vertex::tangent`(xyz + 손잡이 w, glTF 배치, `@location(5)`, 보폭 52→68) — glTF `TANGENT`는 그대로, 없으면 MikkTSpace(`bevy_mikktspace`, C 원본과 바이트 동일 — DCC 툴이 베이크한 프레임), 손으로 만든 메시·프리미티브는 등록할 때 채움(정점 수를 바꾸지 않게 꼭짓점별 결과를 정점별로 합산), 스키닝 컴퓨트가 법선처럼 돌림, 모프 타깃은 탄젠트를 옮기지 않음(TANGENT 모프 미지원), 천은 매 프레임 Lengyel 누적. ② 2026-10-21 노멀 맵: `Material::normal_map`(경로, 비면 없음)·`normal_scale`(glTF `normalTexture.scale`, 1) — 셰이더는 보간 법선에 대해 탄젠트를 Gram-Schmidt로 세우고 비탄젠트 `cross(n, t) * w`(glTF·MikkTSpace 규약, 초록 = +v; DirectX식 맵은 초록 반전), 데칼은 매핑된 법선 위에 섞임. 맵은 데이터라 사이드카와 무관하게 리니어 업로드(Godot가 노멀 맵으로 쓰인 이미지를 그렇게 재임포트하듯; `TextureCache::upload_data`, 같은 이미지를 색으로도 쓰면 사본 둘). group 3이 텍스처별 바인드 그룹에서 머티리얼별로 바뀜(`material_textures`: 텍스처마다 자기 샘플러, (id, 세대)로 캐시, 한 프레임 안 쓰인 그룹은 버림 — 핫 리로드·스트리밍이 새 객체를 만들면 다음 프레임에 반영). `normal_scale` 0(맵 없음·아직 업로드 전)이면 셰이더가 맵을 건너뜀(8비트 평면 128은 0.0039로 디코드돼 모든 면을 기울이므로). glTF `normalTexture`는 내장 이미지를 리니어로 한 번 더 올려 `"<모델>#normal<i>"` 이름으로 등록. **터레인은 2026-11-04부터 읽음**: `Terrain::layer0_normal_path`~`layer3_normal_path`(`Option`, `#[reflect(default)]` — 옛 씬은 평평한 레이어 넷으로 그대로 로드; Unity `TerrainLayer.normalMapTexture`·Godot Terrain3D 텍스처별 노멀 맵), `TextureCache::upload_data`로 리니어 업로드, 청크 생성이 레이어처럼 기다림(실패한 맵은 경고 후 그 레이어만 평평). 셰이더는 네 맵을 스플랫 가중치로 탄젠트 공간에서 섞은 뒤 한 번 적용(Unity 터레인 셰이더식); 터레인은 월드 xz로 타일링하므로 정점 탄젠트 없이 프레임이 고정 — 탄젠트 = +x를 법선에 Gram-Schmidt, 비탄젠트 `cross(t, n)`(평지에서 +z, 같은 uv의 메시에 MikkTSpace가 주는 w = -1과 같음). 맵 없는 레이어는 셰이더가 맵을 건너뜀(레이어별 플래그 `has_normal` — 8비트 128은 0.0039로 디코드돼 기울어지므로) → 기존 터레인은 비트 동일. WebGPU 텍스처 16개 한도: 터레인 group 2가 라이트맵만 빼던 것을 셰이더가 선언한 바인딩만 남기도록 바꿈(`TERRAIN_LIGHT_BINDINGS` — IBL 3장·SSR·반사 큐브는 원래 안 읽음) → 조명 6 + 자체 9 = 15. **2026-11-08 레이어 배열**: 레이어 텍스처를 종류별 `texture_2d_array` 하나로(`terrain_layers` — Godot Terrain3D의 `Texture2DArray`식; Unity·Unreal은 레이어별 바인딩이지만 데스크톱 한도가 훨씬 큼) → 자체 9 → 3. 네 레이어의 포맷·크기·밉 수가 같으면 레벨별 복사(정확, BC 압축 유지), 다르면 가장 큰 레이어 크기의 비압축 배열에 그려 넣음(Terrain3D는 거부, 여기서는 리샘플). 원본의 레지스트리 세대가 바뀌면 다시 채우고, 그 프레임에 아무도 안 쓴 배열은 버림 — 비디오 텍스처는 세대를 안 바꾸므로 터레인 레이어로 쓰면 첫 프레임에 멈춤. **ORM 맵 2026-11-08**: `Terrain::layer0_orm_path`~`layer3_orm_path`(R 오클루전·G 러프니스·B 메탈릭, 리니어, `#[reflect(default)]`; Unity `TerrainLayer.maskMapTexture`) — 배열 하나 더라 자체 4, 조명 포함 10/16. 맵이 터레인의 고정값(러프니스 0.9·메탈릭 0)을 곱하지 않고 대신함(Unity 마스크 맵처럼; 곱하면 메탈릭 0 × 맵 = 0), 맵 없는 레이어는 그 고정값과 오클루전 없음 → 기존 터레인 비트 동일. 오클루전은 메시처럼 간접광에만. 레이어별로 스플랫 가중치로 섞음. 테스트(`pixels_terrain_orm.rs`): G = 하이라이트(머리 위 해), B = 확산광 소실(옆 해), R = 앰비언트만 0·직사광은 비트 동일, 가중치 0인 레이어의 맵은 비트 동일, ORM 맵이 노멀로 읽히지 않음. 경로는 씬 파일·인스펙터·MCP `terrain_write`의 `layerN_orm_path`. **2026-12-11 레이어가 지형 전체에서 타일링됨**(버그 수정, #1807부터): 레이어·노멀·ORM 배열을 가중치와 같은 기본 샘플러(ClampToEdge, 밉 Nearest)로 읽어 `tiled_uv = 월드 xz / 2`가 월드 원점의 2 m 칸 밖에서 잘림 → 그 밖은 레이어 가장자리 텍셀이 늘어난 단색(x·z 둘 다 2 m 넘으면 모서리 텍셀 하나). 레이어 전용 샘플러 `s_layers`(group 3 binding 6, Repeat·삼선형 — 기본 임포트 설정의 재질 텍스처와 같음), 가중치는 여전히 Clamp(반복하면 청크 가장자리가 반대쪽과 섞임). 샘플러 7/16. 테스트(`pixels_terrain_layers.rs`): 빨강/파랑 2텍셀 레이어가 20 m 청크 위에서 같은 폭의 주기로 반복(전엔 화면 전체에 색 전환 한 번, 이제 주기 43~44 px), 노멀 맵·ORM 맵도 같은 주기로, 반반 가중치의 왼쪽 가장자리가 순수 왼쪽 레이어; 뮤테이션 5개 모두 잡힘. 확인: `grep -n "var s_layers" crates/bsengine-rhi-wgpu/src/surface.rs`. **2026-12-01 터레인이 메시의 조명 코드로 셰이딩됨**(Unity 터레인 = 표준 라이팅 위의 서피스, Unreal 랜드스케이프 = 일반 머티리얼 — 셋 모두 터레인을 일반 조명 경로로 그림): 전엔 직접광 사본 + 평면 앰비언트뿐이라 하늘 IBL·라이트 프로브·반사 프로브·SSR을 하나도 안 받았고(하늘 아래서도 하늘 없을 때와 같은 밝기, 메탈릭 레이어는 검정) GI·속도 타깃에 0·"없음"을 씀. 이제 `TERRAIN_WGSL` = `mesh_shading_wgsl!` + 터레인의 `surface()`(레이어를 스플랫 가중치로 섞은 알베도·노멀·ORM) + 메시와 같은 진입점 — 릿 커스텀 셰이더와 같은 이음매(재질 그룹 3 선언과 `material_surface`는 `material_surface_wgsl!`로 분리). 파이프라인도 `opaque_mesh_desc`, 라이트 그룹은 전체(지형 전용 잘린 그룹 `TERRAIN_LIGHT_BINDINGS` 폐기) → 샘플 텍스처 12 + 4 = 16(메시처럼 한도와 같음). 하늘·프로브가 없으면 앰비언트 식이 같아 기존 터레인 픽셀 테스트는 전부 그대로 통과. 테스트(`pixels_terrain_indirect.rs`): 같은 회색 텍스처·러프니스·메탈릭의 메시 바닥과 픽셀 ±1 — 하늘, 메탈릭 레이어의 하늘 반사, 라이트 프로브(빨간 발광 블록), 반사 프로브(초록 천장), 각각 그 빛이 터레인을 바꾼다는 전제와 함께; GI 타깃에 자기 반사율과 `ambient × 반사율`, 가려진 움직이는 물체 위 속도 0, 도는 카메라에서 메시 벽과 같은 속도. **2026-12-01 프로브 캡처가 터레인을 그림**: 캡처 셰이더도 같은 이음매로 — `capture_shading_wgsl!`(직접광 + 평면 앰비언트, IBL·프로브 없음은 그대로) + `material_surface_wgsl!` 또는 `terrain_surface_wgsl!`(`TERRAIN_WGSL`과 같은 텍스트) → `TERRAIN_CAPTURE_WGSL`, 라이트·반사 프로브용 지형 캡처 파이프라인 2개(`capture_pipeline_desc` 하나로 넷 모두). 전엔 캡처가 `draw_calls`만 그려 `TerrainDrawCall` 장면엔 바닥이 없었고, **엔진에선 청크 엔티티가 `MeshRenderer`라 일반 메시 목록에도 들어가 흰 무텍스처 사본이 캡처됨**(메인 패스는 지형을 먼저 그려 같은 깊이의 사본이 `Less`에 떨어지므로 안 보였음; 그림자도 이 사본이 드리움). 캡처도 같은 이유로 면마다 지형을 먼저 그림. 지형 계획(슬롯·레이어 그룹·모델 버퍼)은 캡처 앞으로 옮김. 테스트(`pixels_terrain_capture.rs`, 평면 바닥 — 하네스 큐브 윗면 틴트가 빨강을 지움; 해가 아니라 앰비언트 — 볼륨이 굽히는 첫 프레임은 그림자 맵이 비어 캡처에서 바닥 전체가 그늘): 빨강/회색 지형 바닥이 라이트 프로브가 비추는 면 색을 바꾸고 같은 텍스처의 메시 바닥과 ±1, 흰 사본을 함께 둬도 지형만 있을 때와 ±1(사본만이면 빨강 없음 전제), 반사 프로브로 금속 면이 지형 바닥을 반사. 뮤테이션: 캡처에서 지형 빼기 → 3개 실패, 지형을 메시 뒤에 그리기 → 사본 테스트 실패(173,85,85 vs 163,44,45). **2026-12-02 DDGI가 지형 색으로 바운스**: 트레이스 장면은 청크를 여전히 `dynamic_rows`의 메시(흰 사본)로 추적하지만 알베도는 `gi_scene::surface_of`가 정함 — 청크의 `TerrainSplat::mean_weights`(정점마다 셰이더처럼 합 1로 정규화한 스플랫 가중치의 평균; 에디터 페인트 브러시가 가중치 텍스처와 함께 다시 씀)로 레이어 평균색을 섞고 이미시브 0(렌더러의 지형 경로가 재질을 안 읽음: 흰 base_color·이미시브 없음). 레이어 평균색은 `TextureCache`가 업로드·로케일 전환·핫 리로드 때마다 픽셀에서 잼(`mean_linear_color`: 텍셀마다 GPU처럼 sRGB 디코드 후 평균, 최대 256×256 격자) — 픽셀은 기본으로 업로드 직후 해제되므로 그때가 유일한 기회; GI는 GPU id로 `mean_color_of` 조회. Enlighten(Unity 실시간 GI)·Lumen 서피스 캐시도 알베도 텍스처를 낮은 해상도로 읽음 — 여기선 청크당 색 하나(청크 안의 변화는 못 봄). 테스트: 스플랫맵으로 왼쪽 두 열 빨강 레이어·나머지 초록 → 왼쪽 청크 알베도 (2/3, 1/3, 0)·오른쪽 (0, 1, 0), 눈 레이어로 칠하면 청크 GI 알베도가 그 색에 가까워짐, 평균색은 텍셀 디코드 뒤 평균(sRGB 0·188 → 0.251, 바이트 평균이면 0.112)·해제 뒤에도 남고 편집을 따라감. **2026-12-02 재질 텍스처도**: 메시는 베이스 색 × 텍스처 평균색, 이미시브 × 이미시브 맵 평균색으로 바운스(`surface_of`; 실시간 GI와 라이트맵 베이크의 `static_rows` 공통) — 전엔 계수만이라 glTF(기본 계수 흰색)는 전부 회색으로, 대부분 검은 이미시브 맵은 표면 전체가 빛났음. glTF 내장 이미지는 캐시를 안 거치므로 업로드 때 `TextureCache::record_mean`으로 등록. 테스트: 텍스처 sRGB (255,188,0)·베이스 (0.5,1,1) → (0.5, 0.503, 0), 반흑 이미시브 맵 × (2,4,6) → (1,2,3); glTF 텍셀 sRGB (128,128,255) × 계수. **아직**: 비디오 프레임은 흰색으로(정점 색은 아래 2026-12-04로 닫힘). **2026-12-09 히트에서 텍스처 샘플링**(RT 반사와 DDGI 프로브 광선 공통 `hit_surface`): 재질 알베도 텍스처마다 256² 축소본(밉 포함)을 `texture_2d_array` 한 층에(`gi_albedo`, 최대 64층, 2의 거듭제곱으로 늘림) GPU→GPU로 그려 두고, 삼각형에 UV 셋·층 번호(`GpuTri` +32 B), 인스턴스에 층(`albedo.w`)을 실어 무게중심으로 UV를 보간해 샘플 — 색 = 계수 × 정점 색 × 텍셀(평균은 층이 없을 때만: 아직 업로드 전·배열이 꽉 참). Lumen 소프트웨어 반사의 서피스 캐시와 같은 선택(Unreal·HDRP 하드웨어 RT는 바인드리스, WebGPU엔 없음). 텍스처 세대가 바뀌면 다시 그리고 안 쓰이면 층 해제, 층 배정 변화는 지오메트리 재구성 서명에 포함. 층은 sRGB 저장(선형 8비트면 어두운 텍셀이 12% 밝아짐). 테스트: 반반 칠한 거울 뒤 벽이 거울에 좌우 다른 색(`[0,161,0]`/`[195,0,0]`), 반반 바닥 위 두 프로브가 각자 그쪽 색(움직이는 바닥은 평행이동해 메시 공간 광선이 필요하게), 단색·어두운 텍스처의 닫힌 식, 층 없음 = 평균색, 늦게 온 텍스처가 층만으로 재구성, 공유·재그리기·해제; 뮤테이션 12개 모두 잡힘. **2026-12-10 밉은 ray cone으로**(Ray Tracing Gems 20장, UE·DXR 예제와 같은 계열): 광선은 원뿔 — 히트에서의 폭 = 출발 폭 + 퍼짐각 × t, 밉 = log2(폭 × 삼각형의 텍셀 밀도 / |cos|)(밀도 = √(UV 면적 × 256² / 월드 면적), 인스턴스는 메시 공간에서 — 폭에 `|M⁻¹d|`). 프로브 광선은 구를 나눈 몫 √(4π/광선 수)·출발 폭 0, 반사 광선은 화면 픽셀의 원뿔(같은 깊이의 옆 픽셀 거리 / 거리 = 픽셀 각, 출발 폭 = 각 × 카메라에서 반사면까지; 곡률 항 없음 — 프리패스에 곡률이 없음; 거친 로브는 넓히지 않음 — 프레임마다 로브의 한 방향이고 시간 블렌드가 평균). 전엔 항상 레벨 0이라 먼 잔무늬가 광선이 떨어진 텍셀 하나로 읽혀 프로브 빛이 업데이트마다 흔들리고(11%) 거울이 픽셀마다 반짝임. 테스트: 1텍셀 흑백 바닥 5 m 위 프로브가 업데이트마다 1% 안·회색 바닥과 같음(움직이는 바닥은 8배로 만들어 1/8로 축소 배치 — 메시 공간 폭), 4텍셀 체커 먼 벽이 거울에 픽셀마다 같은 노랑, 70° 기울인 32텍셀 체커 패널도 고르게(cos 항), 반반 벽 경계는 2픽셀 밖에서 순색(두 레벨 위면 번짐); 뮤테이션 8개(레벨 0·+2·출발 폭·두 퍼짐·밀도·cos·인스턴스 길이) 모두 잡힘. 확인: `grep -n "fn hit_texture_lod" crates/bsengine-rhi-wgpu/src/realtime_gi.rs`. **2026-12-11 지형 청크도 층으로**(Lumen이 랜드스케이프 컴포넌트마다 카드에 머티리얼을 그려 두는 것과 같은 방식): 청크 메시를 자기 UV 공간에 래스터화(정점 위치 = uv)하고 프래그먼트마다 그 월드 위치를 지형 셰이더처럼 셰이딩 — 가중치는 청크 uv에서 Clamp, 레이어 넷은 월드 xz / `TILE_SIZE`(2 m, `TERRAIN_TILE_SIZE`로 셰이더와 공유)에서 Repeat — 해서 256² 층 하나에 굽고, 히트는 다른 재질처럼 uv로 읽음(`GiAlbedoSource::Splat`, 계수 흰색). 층 키 = 가중치·레이어 텍스처 + 모델 행렬(월드 위치로 읽으므로; 메시·높이는 키에 없음 — LOD는 같은 uv·같은 면, 청크 변환은 평행이동), 다섯 텍스처 중 하나의 세대가 바뀌면 다시 그림(브러시가 가중치를 교체). 재질 텍스처가 먼저 층을 받고 청크는 그다음(최대 64층 공유; 넘으면 전처럼 평균색). 전엔 청크 전체가 색 하나(레이어 평균색 × 평균 가중치). 테스트: 가중치 반반(u·v 둘 다, 정적·움직임)이 각 반 위 프로브에 그 색, 레이어 줄무늬가 월드 위치에서 1 m마다(51 m 옮겨 만든 메시 — 로컬 위치로 읽으면 반대), 다시 칠하면 한 번 다시 그림, 64청크가 배열을 채워도 재질 텍스처는 층을 받음, 청크 가장자리 가중치는 반대쪽과 안 섞임; 뮤테이션 9개 모두 잡힘. 확인: `grep -n "fn splat_wgsl" crates/bsengine-rhi-wgpu/src/gi_albedo.rs`. **2026-12-14 이미시브 맵도 층으로**: 재질의 이미시브 맵을 알베도 텍스처와 같은 GI 층 배열에 두고(같은 텍스처면 층 하나 공유), 히트에서 같은 uv·같은 밉 레벨로 읽어 `emissive × 텍셀` — 메시 셰이더의 `emissive * map`과 같음. 정적 삼각형은 `uv2_texture.w`(`BakeTriangle::emissive_texture`), 움직이는 인스턴스는 `emissive.w`에 층 번호(없으면 -1). 층이 없으면(아직 GPU에 없거나 배열이 참) 전처럼 맵 평균이 든 발광. 전엔 줄무늬 하나만 빛나는 판도 판 전체가 그 몫만큼 빛났음. 테스트: 빨강/초록 반반 맵 × 2 바닥이 각 반 위 프로브에 그 색(`[1.80, 0.19, 0]`·`[0.20, 1.80, 0]`, 정적·50 m 옮겨 만든 움직임), 층 없는 맵은 평균색(계수 빨강이 아니라 평균 노랑), 늦게 도착한 맵은 정적 지오메트리를 다시 만듦(발광은 그대로라 층만이 재빌드 원인), 알베도·이미시브 맵이 같은 텍스처면 층 하나. 확인: `grep -n "emissive_layer" crates/bsengine-rhi-wgpu/src/realtime_gi.rs`. **2026-12-14 오프라인 베이크도 히트에서 텍스처**: `--bake`가 실시간 GI와 같은 층(`gi_albedo`: 알베도 텍스처·지형 청크의 칠한 혼합·이미시브 맵, 256²)을 그려 CPU로 읽어 오고(`gi_albedo::read_back_layers`) `BakeInput::textures`로 넘김 — 삼각형은 계수 + 층 번호, 히트에서 그 uv의 텍셀을 곱함(바이리니어·반복·sRGB 디코드 뒤 혼합, 밉 0: 많은 샘플이 텍셀 발자국을 평균하므로 실시간의 레이 콘이 필요 없음). CPU 기준 트레이서·GPU 베이커(층 배열 바인딩 7·8)·프로브 베이크 모두. Unity 메타 패스·Godot 알베도 아틀라스처럼 재질의 저해상도 렌더를 읽는 방식이고, 실시간 GI와 같은 층이라 라이트맵과 옆 프로브가 같은 색을 바운스. 전엔 표면마다 평균색 하나(빨강/초록 반반 바닥 → 양쪽 다 노랑), 지형 청크는 평균 가중치의 평균 레이어색. 층이 없으면(렌더러 없음, 64층 초과) 경고하고 전처럼 평균색. 테스트: 반반 텍스처 바닥 위 두 판이 각자 반쪽 색(CPU·GPU, 알베도·이미시브 맵, 계수의 세기까지), 반반으로 칠한 지형 위 두 판, `bsengine-bake`의 줄무늬 바닥(CPU·GPU 일치, 반복 uv, 프로브), 샘플러 단위 테스트. 확인: `grep -n "fn read_back_layers" crates/bsengine-rhi-wgpu/src/gi_albedo.rs`. **2026-12-15 정점 색도 히트에서 보간**: `BakeTriangle::colors`(꼭짓점별 정점 색)를 광선이 닿은 점의 무게중심으로 섞어 알베도에 곱함 — 메시 셰이더가 보간한 `in.col`을 곱하는 것과 같음(Unity 메타 패스·Lightmass도 렌더된 재질 그대로). CPU 트레이서·GPU 베이커(`GpuTri`의 `albedo`가 꼭짓점 0, 끝에 `albedo1`·`albedo2` +32 B)·실시간 `hit_surface`(꼭짓점이 다르거나 층을 읽는 삼각형만 무게중심 계산) 모두. 전엔 삼각형마다 세 꼭짓점의 평균이라 그러데이션으로 칠한 메시가 전체에서 평균색을 바운스. 테스트: 빨강·초록·파랑 꼭짓점의 32 m 삼각형 하나 위 두 받는 면/프로브가 각자 밑의 색(가중치 (1/2,1/8,3/8)·거울; 평균이면 둘이 같음) — CPU·GPU 베이크(서로 3% 안), 실시간 정적·50 m 옮겨 만든 움직임(1% 안). 확인: `grep -n "pub colors" crates/bsengine-bake/src/scene.rs`. **2026-12-15 프로브 캡처가 lit 커스텀 셰이더의 `surface`로 그림**(3 PR 중 1; 다음은 트레이서·베이크의 albedo 층, 그다음 HDR emission): 라이트·반사 프로브 캡처가 lit 셰이더마다 작성자 소스 + `PROBE_CAPTURE_LIT_WGSL`(캡처 셰이딩 + `material_surface`)로 만든 파이프라인 둘(라이트 Ccw·반사 Cw)로 그 메시를 그림 — 전에는 커스텀 셰이더 메시를 모두 `Material`로 그려 화면에서 초록인 패널을 빨강으로 반사. 세 엔진 모두 실제 머티리얼로 캡처(Unity Meta pass·Godot·Lumen 카드). 캡처 모듈이 메인 패스의 이름을 갖춤: `var<private> camera: CameraUniform`을 `fs_capture`가 채움(프로브 위치·면 방향·프레임 시간, 바인딩 변경 없음), `VertOut`에 `curr_clip`·`prev_clip`·`lm_uv`. 캡처에서만 컴파일 안 되는 surface(메인 패스 전용 함수, 예: `fragment_velocity`)는 셰이더를 거부하지 않고 캡처만 재질로(경고); 언릿은 재질로(최종 색만, albedo와 빛을 나눌 수 없음). 테스트: 아래 면만 초록으로 바꾸는 lit 패널의 반사가 초록(컬링 방향까지), -x 면만 초록인 벽이 라이트 프로브로 초록 번짐, 캡처의 `camera.cam_pos`=프로브(y=2; 화면 카메라 y=3)·`camera.time`(0 s 빨강/10 s 초록), 폴백·언릿은 빨강. 확인: `grep -n "PROBE_CAPTURE_LIT_WGSL" crates/bsengine-rhi-wgpu/src/surface.rs`. **2026-12-16 트레이서·베이크가 lit 커스텀 셰이더의 albedo를 읽음**(3 PR 중 2; 다음은 HDR emission): lit 셰이더로 그리는 렌더러는 `GiAlbedoSource::Lit` — 셰이더의 캡처 모듈에 붙인 `vs_gi_albedo`/`fs_gi_albedo`(`gi_albedo_lit_wgsl`)로 메시를 UV0에 래스터라이즈해 `surface(in).albedo`를 `gi_albedo` 층에 그림(Unity Meta pass·Godot `bake_render_uv2`·Lumen 카드와 같음). 층은 렌더러마다 하나(키: 셰이더·엔티티·메시·재질 해시), 처음 그린 자리의 모습을 유지(움직여도 다시 안 그림), 셰이더 재컴파일·메시·재질·맵 변경 때 다시 그림; 64층 풀을 텍스처 다음으로 공유, 넘치면 평균색(경고). 정점 색은 층에 흰색으로 넣고 트레이서가 히트마다 곱함(두 번 곱하지 않음), 눈은 각 점의 법선 방향 1 m. `gi_scene`은 `WgpuSurface::lit_shader_has_gi_albedo`가 참일 때만 Lit 소스를 줌 — 컴파일 중·언릿·캡처 불가 surface는 예전처럼 재질(텍스처 층 포함). 베이크는 `WgpuSurface::read_back_gi_layers`로 같은 층을 읽음. 테스트: 월드 x로 빨강/초록을 고르는 lit 바닥이 각 프로브 아래 그 색으로 번짐(정적·50 m 옮겨 만든 움직임), 재질 base_color×텍스처 닫힌 식, 정점 색 0.5가 한 번만, 핫 리로드로 다시 그림, 그릴 수 없는 소스는 평균색, 베이크 읽기는 빨강/초록 텍셀. 확인: `grep -n "fn fs_gi_albedo" crates/bsengine-rhi-wgpu/src/surface.rs`. **2026-12-16 lit 커스텀 셰이더의 emission(HDR)**(3 PR 중 3, 완료): `fs_gi_albedo`가 `surface(in).emissive`를 두 번째 타깃으로 써서 `gi_albedo` 옆 `Rgba16Float` emission 배열의 같은 층에 그림(Unity Meta pass·Lumen 서피스 캐시처럼 emissive를 별도 포맷으로 — sRGB 바이트는 1을 못 넘음). 배열은 lit 층이 생기기 전엔 1층, 생기면 albedo 배열과 같은 크기. 트레이서(프로브 업데이트·RT 반사)는 emissive 층 번호가 `GI_EMISSION_LAYER_BASE`(64) 이상이면 emission 배열에서 읽고 계수 1; lit 렌더러의 재질 emissive 맵은 따로 층을 받지 않음(surface의 emission이 전부), 층이 없으면 렌더러 평균 emission. 베이크는 층을 읽어 가장 밝은 채널로 나눈 sRGB 텍스처 + 그 값을 emissive 계수로(Unity 라이트매퍼가 메타 패스 emission을 RGBM으로 받듯). 또 `--bake`가 정적 렌더러의 커스텀 셰이더 컴파일을 기다림(`not_ready`, 전엔 컴파일 전에 모으면 조용히 재질로 구움; 로드·컴파일 실패는 안 기다림). 테스트: 4 빨강/2.5 초록 emission 바닥이 프로브를 1 넘게 밝힘(정적·움직임, 텍스처가 층 0을 먼저 차지해 emission 배열이 2층으로 자라야 함), 재질 emissive가 surface를 거쳐 나오고 재질 맵은 층을 안 받음, 층 없으면 평균, RT 반사가 lit 패널의 빨간 빛을 비춤, 베이크 읽기 계수 4·초록 sRGB 207, `--bake` 끝단(CPU·GPU) 판 아래 빨강/초록 2 넘게·파랑 재질 아님. 확인: `grep -n "GI_EMISSION_LAYER" crates/bsengine-rhi-wgpu/src/realtime_gi.rs`. **2026-12-04 오프라인 베이크에 지형**: `--bake`가 지형 청크를 가림·바운스로 트레이스(`gi_scene::terrain_rows`, 삼각형 `renderer = NO_LIGHTMAP` — BVH에는 들어가고 아틀라스 자리는 없음; 지형은 프로브로 받음 = Unity "Contribute GI + Receive GI: Light Probes"). 전엔 `LightmapStatic` 행만이라 지형 위 정적 물체가 아래에서 하늘빛을 받고 땅색 바운스가 없었고, 굽힌 프로브도 같음. 또 베이크가 메시만 기다려 텍스처가 오기 전에 트레이스(#2108의 평균색이 베이크에선 흰색) → 지형 청크와 정적 재질 텍스처·이미시브 맵도 기다림. 테스트: 빨간 지형 위 아래 향한 판의 라이트맵 G < 0.1R, 굽힌 프로브 아래쪽 G < 0.3R(SH 3밴드 링잉); 빨간 텍스처 바닥 위 판 G < 0.15R. **2026-12-09 지형 자체의 라이트맵**: `Terrain` 엔티티에 `LightmapStatic`을 붙이면(Unity "Receive GI: Lightmaps") 지형 전체가 아틀라스 사각형 **하나**를 씀(Unity의 지형당 `lightmapScaleOffset` 하나; Unreal은 컴포넌트마다 — `.lightmaps`는 이름으로 적용되는데 청크는 하이트맵 로드 뒤 이름 없이 생기고 브러시가 다시 만들므로 Unity 쪽). 청크 `uv2` = 지형 전체에서의 위치(`terrain_chunking`, 위치 기준이라 LOD·청크 경계에서 같은 값), 베이크는 그 지형의 LOD 0 청크를 지형 이름의 렌더러 하나로 굽고(아닌 지형은 여전히 `NO_LIGHTMAP` 트레이스 + 프로브), 앱의 `sync_terrain_lightmaps`가 지형의 `Lightmap`을 청크에 복사(씬 로드 전·베이크 후 적용 모두), 렌더러는 청크를 메시처럼 라이트맵으로 셰이딩 — `Baked` 라이트 건너뜀, 디렉셔널이면 레이어 노멀 맵에 방향 적용; 아틀라스 레이어는 메시·지형 드로를 한 번에 배정. 테스트: 같은 라이트맵의 메시와 픽셀 ±1(사각형 둘), 메시·지형이 서로 다른 아틀라스를 한 프레임에, 베이크된 해 건너뜀, 디렉셔널 닫힌 식, 두 청크 지형의 `--bake`(CPU·GPU)에서 오른쪽 청크의 상자 그림자가 지형 전체 uv2 자리에. 한계: 사각형이 정사각형이라 정사각형 아닌 지형은 텍셀이 늘어남, 레이어 1024²×4에 안 들어가면 씬 밀도가 낮아짐(기존 규칙). 확인: `grep -n "fn sync_terrain_lightmaps" crates/bsengine-app/src/terrain.rs`. **2026-12-04 정점 색**(2026-12-15부터 평균 대신 히트에서 보간, 위): GI 삼각형의 알베도 = 재질 알베도 × 세 꼭짓점 색의 평균(`realtime_gi::world_triangles` — 베이크·실시간 정적 공통); 움직이는 메시는 삼각형(정점 색) × 인스턴스(재질)로 `hit_surface`에서 곱함 — 메시 셰이더의 `texture * in.col * base_color`와 일치, 전엔 glTF `COLOR_0`로 칠한 메시가 흰색으로 바운스. 테스트: 빨강·초록·파랑 꼭짓점 → 재질/3; 주황 정점 색 바닥이 정적·움직임 둘 다 프로브에 주황. 테스트(`pixels_terrain_normals.rs`): +x·-x에서 비춘 평지에 +u 맵 → 밝아짐·어두워짐(탄젠트 부호), +z·-z에서 +v 맵(손잡이), 가중치 0인 레이어의 맵은 비트 동일·절반 가중치는 중간. 노멀 경로는 씬 파일, 반사 인스펙터, 2026-11-06부터 MCP `terrain_write`의 선택 인자 `layerN_normal_path`로 설정(계층 창의 "터레인 만들기"는 하이트맵만 묻고 나머지는 인스펙터에서). **커스텀 셰이더는 2026-11-03부터 읽음**: 셰이더 그래프에 `Normal` 노드(머티리얼 노멀 맵을 메시 탄젠트 프레임에서 적용한 월드 법선, 맵이 없으면 정점 법선 — Unreal PixelNormalWS·Unity Normal Vector(World)·Godot `NORMAL_MAP` 뒤 `NORMAL`; 세 엔진 모두 그래프에 맵을 다시 디코드시키지 않고 머티리얼이 만든 법선을 줌)와 그걸 쓰기 위한 `Dot` 노드(같은 폭 벡터 둘 → f32, 스칼라·폭 다른 쌍은 브로드캐스트하지 않고 거부). 생성 셰이더의 `normal_mapped`는 `normal_map_wgsl!`의 바이트 사본(크레이트가 렌더러 아래라 `concat!` 불가, `the_shadergraph_normal_map_matches_the_mesh_pipelines`가 비교). 직접 쓴 WGSL은 그동안 탄젠트를 아예 선언할 수 없었음 — 커스텀 파이프라인의 정점 레이아웃이 라이트맵 UV·탄젠트 이전에 쓴 location 0~3짜리 사본이라 `@location(5)`를 선언하면 파이프라인 생성 실패; 이제 메시 파이프라인과 같은 표(`MESH_VERTEX_ATTRIBUTES`). **릿 커스텀 셰이더 2026-11-06**: 그래프의 `LitOutput` 노드(포트 `base_color`·`normal`(월드)·`metallic`·`roughness`·`occlusion`·`emissive`, 전부 선택) 또는 첫 줄이 `// bsengine: lit`인 WGSL의 `fn surface(in: VertOut) -> Surface`. `fs_main`을 `surface`(재질)와 `shade`(조명)로 나눠 렌더러가 작성자 절반 뒤에 `MESH_LIT_WGSL`을 붙임 — 조명 코드는 표준 재질과 같은 텍스트이고 파이프라인 정의도 같은 함수(`opaque_mesh_desc` 등)라 어긋날 수 없음. 안 이은 포트는 엔티티의 재질 값(Unity·Unreal의 상수 기본값과 다른 선택: 그래프는 공유되고 재질은 엔티티별). 불투명·SSR 프리패스·투명 파이프라인을 모두 가져 그림자·라이트·IBL·프로브·라이트맵·데칼·SSR·SSGI·속도·MSAA·블렌딩을 받음(`pixels_lit_custom.rs`: 아무것도 안 이은 `LitOutput` = 표준 재질과 바이트 동일, 기능별로). 언릿 커스텀 셰이더(`Output`, 전체 WGSL)는 그대로 작성자가 최종 색이고 노멀 버퍼에 쓰지 않음(SSR 한계 절). **아직**: 정점 단계는 엔진 것(변위 없음); `surface`에서 라이트 그룹을 읽으면 거부(SSR 프리패스의 그룹 2가 비어 있음); 투명도는 2026-12-17부터 `surface`가 픽셀마다(`Surface.alpha`, 기본은 재질 opacity; 첫 줄 `// bsengine: lit transparent`면 재질 opacity가 1이어도 투명 패스 — Unity Surface Type·Unreal Blend Mode처럼 셰이더 수준의 정적 선택, 그래프는 `LitOutput.alpha`를 이으면 이 지시자; 확인: `grep -n "SURFACE_BLENDS" crates/bsengine-rhi-wgpu/src/surface.rs`; alpha 클립(컷아웃)은 아래 '알파 클립' 줄); 실시간 GI·RT 반사·라이트맵 베이크는 lit 커스텀 셰이더를 `surface`로 읽음(2026-12-15 프로브 캡처, 2026-12-16 트레이서·베이크의 albedo와 HDR emission, GI 절); 언릿 셰이더는 여전히 표준 재질로; 파이프라인 5개를 메인 스레드에서 컴파일(릴리스 Radeon iGPU, 처음 보는 소스: D3D12 약 0.8 s·Vulkan 약 0.65 s, 언릿은 2~4 ms; 같은 소스를 다시 컴파일하면 15 ms 안팎이므로 드라이버 캐시로 보임) — ⚠️ 이 "메인 스레드"는 낡음: 2026-11-09 #2057부터 디바이스 쪽 컴파일은 자기 스레드에서(naga 검증 약 4 ms만 프레임 안), 끝날 때까지 표준 재질로 그리고 다음 프레임 시작에 받음(Unreal의 기본 재질 대체와 같음). 확인: `grep -n "custom shader compile" crates/bsengine-rhi-wgpu/src/surface.rs`. 2026-12-17 이 문장을 근거로 이미 닫힌 격차를 다시 제안했다가 코드에서 발견. 테스트(`pixels_shadergraph.rs`): `Normal * 0.5 + 0.5`를 색으로 — 맵 없음 +y(초록), +u 45° 맵 → 빨강↑, +v 45° 맵 → 파랑↑(손잡이); 탄젠트를 색으로 내는 손 WGSL이 빨강. **프로브 캡처는 2026-11-02부터 읽음**: 라이트·반사 프로브 캡처 셰이더(`PROBE_CAPTURE_WGSL`)가 노멀·ORM(메탈릭·러프니스·오클루전)·이미시브 맵을 메인 셰이더와 같은 식으로 적용 — 캡처 패스는 이미 같은 머티리얼 바인드 그룹과 모델 버퍼를 묶고 있었고 셰이더가 알베도만 읽었음(세 엔진 모두 캡처가 화면의 머티리얼을 그대로 렌더). `normal_mapped`는 `normal_map_wgsl!` 매크로로 두 셰이더가 공유, 캡처의 `ModelUniform`은 `opacity`에서 끊긴 접두사였던 것을 전체로. 테스트(`pixels_reflection_probe.rs`, 거울 바닥이 비추는 캡처): 검은 이미시브 맵 → 반사 없음, 오클루전 0 → 검은 천장과 같음, 60° 기울인 노멀 맵 네 방향이 평평한 천장보다 밝고/어둡게 캡처, 메탈릭 1 × 맵 0 = 메탈릭 0, 러프니스 1 × 맵 0.2 = 러프니스 0.2와 동일 — Vulkan·DX12. 뮤테이션 P1~P6(러프니스 G는 처음 살아남음 → 등가 테스트 추가). ③ 2026-10-21 ORM·이미시브 맵: `Material::orm_map`(R 오클루전·G 러프니스·B 메탈릭, 리니어 — glTF 규약, Unreal·Godot ORM)·`occlusion_strength`(glTF `occlusionTexture.strength`, 1)·`emissive_map`(sRGB). G·B는 `roughness`·`metallic` 계수를 곱하고(glTF 정의), 이미시브 맵은 `emissive`를 곱함; 오클루전은 간접광(앰비언트·IBL·프로브·라이트맵·반사)에만, 직접광은 그림자가 이미 처리. 맵이 없으면 흰색(정확히 1.0)이라 계수가 그대로 — 기존 씬은 픽셀 하나 안 바뀜. 메시 경로 샘플 텍스처 12 + 4 = 16(WebGPU 한도와 같음). **glTF 머티리얼을 이제 실제로 가져옴**(전에는 알베도 텍스처만, 계수는 전부 기본값이었음): baseColor·metallic·roughness·emissive 계수, `BLEND`면 알파를 불투명도로, metallicRoughness·occlusion이 다른 이미지면 임포트 때 한 장으로 합침(크기 다르면 최근접), metallicRoughness만 있으면 R을 오클루전으로 읽지 않음(strength 0). ⚠️ glTF 기본값은 metallic 1·roughness 1이라 계수를 안 적은 모델은 금속으로 보임(스펙대로, 다른 엔진도 같음). ④ 2026-10-21 디렉셔널 라이트맵(Unity Directional 모드·Unreal 라이트맵의 방향 성분·Godot `directional`과 같은 계열): 베이크가 텍셀마다 들어온 빛의 휘도 가중 평균 방향 v(월드 공간, |v| ≤ 1)를 레이어 옆 `lightmap_N_dir.png`(`v * 0.5 + 0.5`, 선형 — `srgb: false` 사이드카)로 씀 — CPU·GPU 백엔드 둘 다, 딜레이션도 같이, `Baked` 라이트의 직접광은 그 라이트 쪽. `.lightmaps` 항목의 `direction`(없으면 비 디렉셔널로 로드 — 옛 파일 호환), 쿡은 데이터가 적은 경로를 그대로 따라가 패키지에 포함. 셰이딩은 라이트맵 값에 `(1 + v·n) / (1 + v·n_bake)`를 곱함 — n은 노멀 맵·데칼이 바꾼 법선, n_bake는 베이크가 본 정점 법선이라 평평한 면은 정확히 기존 값(1.0). 방향은 같은 아틀라스의 `MAX_LIGHTMAPS` 위 레이어(바인딩 추가 없음), 방향 텍스처도 데이터라 리니어 업로드. 확인: `grep -n "fn lightmap_directionality" crates/bsengine-rhi-wgpu/src/lightmap.rs`, 확인: `grep -n "fn material_from_gltf" crates/bsengine-gltf/src/plugin.rs`, 확인: `grep -n "fn normal_mapped" crates/bsengine-rhi-wgpu/src/surface.rs`, 확인: `grep -n "pub tangent" crates/bsengine-rhi-wgpu/src/mesh.rs` | 셋 다 |
| 렌더링 | ~~비네트~~ 닫힘 | 이 표에 없던 격차 — `vignett` → 0(2026-12-30) → `Vignette`(카메라 컴포넌트: intensity·smoothness·color), 톤 커브 전 선형 HDR에(Unity URP·Unreal과 같음; Godot은 내장 없음), URP의 타원 모양. UI에는 안 걸림. 중심 이동·정원형(Unity center·rounded)은 없음. 확인: `grep -n "apply_vignette" crates/bsengine-rhi-wgpu/src/post_process.rs` | Unity·Unreal |
| 렌더링 | **알파 클립(컷아웃)** -- 메인 패스·깊이 프리패스·그림자·프로브 캡처·lit 커스텀 셰이더·GI 트레이서(재질·lit 셰이더) 닫힘 | 이 표에 없던 격차 — 2026-12-17 lit 셰이더 alpha(#2127) 뒤 grep: 재질 셰이더에 `discard` 0(SMAA만), glTF 로더 주석 "`MASK` is a cutout, not supported, and drawn opaque", 표준 재질은 알베도 텍스처의 alpha를 아예 안 읽음(`BLEND`도 `baseColorFactor.a`만). 세 엔진 모두 "재질 모드 + 임계값"(Unity Alpha Clipping·Threshold, Unreal Masked·Opacity Mask Clip Value, Godot Alpha Scissor), glTF `MASK`+`alphaCutoff`(기본 0.5). 2026-12-17 PR 1: `Material::alpha_cutoff`(0 = 끔, `#[reflect(Default)]`라 옛 씬 그대로), alpha = 알베도 텍스처 alpha × opacity(투명 블렌드도 이 값 -- glTF `BLEND`와 세 엔진대로; 이전엔 텍스처 alpha 무시), `fs_main`·`fs_ssr_normal`이 `discard`, 깊이 프리패스는 cutoff 있는 드로만 `fs_depth_clip` 파이프라인(불투명은 깊이 전용 경로 유지 -- Unreal이 Masked를 따로 그리는 이유), glTF `MASK`는 opacity 1 + `alphaCutoff / baseColorFactor.a`. 2026-12-18 PR 2: 그림자 패스 셋(방향광 캐스케이드·스포트 레이어·포인트 큐브)에 cutoff 있는 캐스터 전용 파이프라인(`shadow_clip_wgsl`·`point_shadow_clip_wgsl`, 같은 깊이 상태·바이어스 + 재질 그룹 + `discard`) -- 그런 캐스터는 인스턴싱 배치에서 빠지고 패스 끝에 하나씩(`draw_clipped_casters`, 인스턴싱 없는 어댑터도 같은 경로), 나머지는 프래그먼트 없는 경로 그대로(Unity ShadowCaster·Unreal 마스크 그림자 깊이·Godot alpha scissor 그림자와 같은 임계값); 라이트·반사 프로브 캡처(`fs_capture`, 둘이 공유)도 `fs_main`처럼 `discard`. 2026-12-21 PR 3: lit 커스텀 셰이더의 깊이 프리패스·그림자도 자기 `surface` alpha로 -- 프리패스는 셰이더 메인 모듈의 `fs_depth_clip_surface`(`LitCustomPipelines::depth_clip`), 그림자는 셰이더별 캡처 모듈의 `fs_shadow_clip_lit`·`fs_point_shadow_clip_lit`(`LitCustomPipelines::shadow_clip`, 그룹 2 빈 레이아웃 -- 그림자 패스는 그리는 중인 그림자 맵이 든 조명 그룹을 못 묶음), 뷰는 `clip_view_buffer`(그림자 뷰마다 캡처 유니폼 하나: 빛의 행렬 + 프레임 카메라 -- Unity ShadowCaster처럼 `camera.cam_pos`는 카메라, 포인트 거리는 새 `light_pos`); 셰이더가 캡처 모듈로 컴파일 안 되면 예전처럼 재질 텍스처 alpha. 2026-12-22 PR 4: GI 트레이서 셋(실시간 프로브·RT 반사·오프라인 베이크, 그림자 레이 포함)이 구멍을 통과 -- 세 트레이서가 공유하는 `trace.wgsl`의 `traverse_tree`가 best보다 가까운 히트마다 소비자 훅 `hit_passes`를 물음(Unreal 하드웨어 RT의 Masked any-hit, Unity Progressive Lightmapper의 컷아웃 재질과 같은 히트별 alpha 검사), 임계값은 `cutoff / opacity`(`BakeTriangle::alpha_clip` → 삼각형 `albedo.w`, 움직이는 메시는 인스턴스의 `clip.x`)라 텍스처 alpha만 비교, alpha는 레벨 0(먼 밉은 잎을 가늘게 함), 텍스처·층 없으면 alpha 1; CPU 기준 트리는 `Bvh::of_scene`이 같은 검사(`Bvh::stops`). 정적 cutoff가 바뀌면 트리 재구축(`signature`). 2026-12-23 PR 5: lit 커스텀 셰이더도 GI에서 뚫림 -- GI albedo 층(`fs_gi_albedo`)의 alpha가 1 대신 `surface`의 alpha, lit 렌더러의 임계값은 opacity로 나누지 않은 `alpha_cutoff`(`gi_scene::alpha_clip`; 셰이더 패스들과 같은 비교). 층은 색처럼 한 번 그리므로 시간으로 움직이는 디졸브는 그려진 때의 모양. 2026-12-29 PR 6: MSAA alpha-to-coverage -- MSAA가 켜진 불투명 컷아웃(`alpha_cutoff` > 0)은 `fs_main_coverage` + `coverage_mesh_desc` 파이프라인(표준·lit 커스텀)으로, alpha를 `(a - cutoff)/fwidth(a) + 0.5`로 날카롭게 해 샘플 coverage로(Unity URP alpha-to-mask, Godot Alpha-To-Coverage와 같음; 자동, 재질 설정 없음). **2026-12-29 — 밉 커버리지 보존**: 임포트 설정 `alpha_coverage`(Unity Preserve Coverage)로 각 밉의 알파를 보정해 멀리서 잎이 가늘어지지 않는다. glTF `MASK` 모델의 내장 이미지는 자동 적용. 남음: 반투명 패스의 컷아웃은 픽셀 단위. 확인: `grep -n "preserve_coverage" crates/bsengine-rhi-wgpu/src/texture.rs`, `grep -n "alpha_cutoff" crates/bsengine-rhi-wgpu/src/surface.rs`, `grep -n "hit_passes" crates/bsengine-bake/src/trace.wgsl`. |

**있는 것으로 확인된 것**(존재만, 품질 비교는 아님): 메시 LOD(`LodLevels`), 오클루전·프러스텀 컬링, SSAO, 블룸, 톤맵·노출,
TAA, SSR, 데칼, 볼류메트릭 포그, 라이트 프로브, IBL, 래그돌, 차량, IK, 리타기팅, 타임라인, 에디터 언두, 세이브, 게임패드, 오디오
리버브 버스·오클루전, 천, 내비메시, 네트워킹 RPC, 터레인, 비주얼 스크립팅, 셰이더 그래프.

### 구조 문제

> **2026-10-27 재확인:** 아래 네 항목 중 앞의 셋은 닫혔다(마지막 GPU 검증만 남음). ECS 항목은 "고쳐서"가 아니라
> **방향을 바꿔서** 닫혔으므로, `grep -c multi_threaded Cargo.toml` → 0을 보고 다시 열지 말 것.

- ~~**ECS가 단일 스레드.**~~ `Cargo.toml`의 `bevy_ecs`·`bevy_app`이 `default-features = false`에 `multi_threaded`가 없어 모든
  스케줄이 단일 스레드 실행기로 돈다(`grep -c multi_threaded Cargo.toml` → 0). 렌더도 별도 스레드 없이 같은 스레드. Unity
  (Job System·DOTS)·Unreal(태스크 그래프·렌더 스레드)과 규모 차이의 뿌리.
  **→ 방향 변경으로 닫힘(2026-09-29, 사용자 결정).** `multi_threaded` 실행기는 켜지 않는다: Update에서 순서 없는 충돌
  쌍이 400개였고 그중 277개가 `&mut World` 배타 시스템이라 병렬로 얻는 것이 없고, 스크립트·타임라인 순서가 비결정적이
  되면 E2E 리플레이가 깨진다. 세 엔진도 게임플레이는 한 스레드에서 고정 순서로 돌리고 하위 시스템 안을 병렬화한다. 그래서
  시스템별 프레임 시간을 먼저 재고(#1910, `measure_frame_time_by_system`) 가장 무거운 곳을 순서가 바뀌지 않게
  병렬화했다(#1911, 드로 리스트 컬링을 rayon으로). `multi_threaded` 0은 의도된 값이다.
- ~~**에디터 플러그인 한 파일이 94,553줄**~~(`crates/bsengine-editor/src/plugin.rs`; 제품 코드 약 3만 줄 + 30,272행부터 테스트).
  다음으로 큰 것은 `scripting/src/ops.rs` 11,939줄, `rhi-wgpu/src/surface.rs` 8,490줄.
  **→ 닫힘(#1909).** `plugin/` 디렉터리로 분할(`mod.rs` 209줄, 도구는 그룹별, 시스템은 역할별, 테스트는 그룹별). 2026-10-27
  기준 레포에서 가장 큰 `.rs`는 `rhi-wgpu/src/surface.rs` 13,071줄, `scripting/src/ops.rs` 11,502줄.
- ~~**삭제된 zoo 컴포넌트의 주석 잔재.**~~ `scripting/src/ops.rs`에 `// <이름>: <필드들>` 형태 220줄(1888~2110행), DOF·모션 블러·컬러
  그레이딩 스냅샷 자리에는 static 없이 주석만 남음.
  **→ 닫힘(#1906·#1913·#1915).** ⚠️ #1906은 지웠다고 적었지만 277줄이 남아 있었다(#1913) — 삭제 PR은 지운 뒤 같은 패턴을
  다시 세어 0인지 확인할 것.
- **실제 GPU 검증 없음.** CI는 lavapipe(Ubuntu)·Metal(macOS)·Windows 러너라 BC 압축·성능 수치가 실제 데스크톱 GPU에서
  확인된 적 없다(아래 "플랫폼" 절과 같은 사실).
  **→ Windows는 2026-10-29에 실제 하드웨어로 확인했다**(아래 "플랫폼" 절): RTX 3060과 Ryzen 내장 Radeon, 각각 Vulkan·D3D12.
  Linux 실제 GPU·macOS·Wayland는 여전히 없다.

### 내 최근 작업의 결함 — 압축 텍스처가 패키지에 인코딩된 채 실리지 않는다

세 엔진 모두 **빌드 때** 압축된 블록을 게임에 싣는다(Unity Library → 빌드, Unreal 쿠킹, Godot `.ctex`). #1904는 **런타임 첫
업로드 때** 인코드하고 결과를 `<프로젝트>/.bsengine_cache/mips`에 캐시한다. 패키저(`bsengine-asset/src/cook.rs`)는 밉
캐시를 다루지 않으므로(`grep -ciE "compress|mips" crates/bsengine-asset/src/cook.rs` → 0):
- 플레이어마다 첫 실행에 2048² 한 장당 약 0.5초(릴리스)를 프레임 스레드에서 치른다.
- 캐시 디렉터리에 쓸 수 없는 설치 위치(읽기 전용)에서는 **매 실행** 인코드한다(쓰기 실패 시 체인이 RAM에만 남음).
- 기본값이 `None`이라 E2E·패키징 테스트는 이 경로를 한 번도 지나지 않는다 — 그래서 CI가 못 잡았다.
지금 이 경로를 타는 게임은 없다(모든 `.meta`가 기본값). 고칠 방향: `cook`이 압축 텍스처의 블록 체인을 인코드해 pak에
넣고, 런타임은 pak의 블록을 먼저 읽는다.

**→ 닫힘(2026-09-29, 4단계 첫 PR).** `--package`가 사이드카에 압축이 켜진 텍스처마다 밉 캐시 파일을 미리 만든다
(`bsengine_asset::cook::package_with_precook` + `bsengine_rhi_wgpu::precook_mip_cache`; 에셋 크레이트는 GPU 크레이트에
의존하면 안 되므로 함수로 넘긴다). 파일 이름은 디코드된 픽셀·크기·인코딩의 해시라 런타임이 찾는 이름과 같고, 바이트까지
같음을 테스트가 단언한다. 두는 곳은 `.bsengine_shipped/mips`: loose 패키지는 그 디렉터리, pak·단일 실행 파일은 같은
접두사의 아카이브 항목. **쓰기 가능한 캐시(`.bsengine_cache/mips`)와 일부러 분리** — 그쪽은 시작할 때 2주 미사용 파일을
청소하므로, 거기 두면 한 달 만에 켠 플레이어가 동봉 파일을 잃는다. 레지스트리는 인코드 전에 동봉 파일을 먼저 찾고
(`set_shipped_mip_cache`), 창·헤드리스 런타임은 pak이 있으면 아카이브 조회를 설치한다. 확인:
`grep -n "precook_mip_cache\|SHIPPED_MIP_DIR" crates/bsengine-rhi-wgpu/src/texture.rs`.

### 순서 (2026-09-29, 사용자 결정)

**기록 → 삭제·정리 → 구조 수정 → 나머지 기능 격차.**
1. **기록** — 이 절.
2. **삭제·정리** — zoo 주석 잔재 등 죽은 코드. 구조 작업 전에 해서 옮길 코드를 줄인다.
3. **구조** — 에디터 플러그인 파일 분할(기계적, 위험 낮음, 이후 모든 작업의 충돌을 줄임)을 먼저, 그다음 ECS 멀티스레딩.
   기능을 넣기 전에 해서 새 기능이 단일 스레드를 전제로 짜이지 않게 한다.
4. **기능 격차** — 맨 앞은 위 압축 패키징 결함, 그다음 게임을 만들 때 먼저 부딪히는 것(캐릭터 컨트롤러, 입력 액션 맵),
   그다음 기본 후처리(반사 프로브, DOF, 컬러 그레이딩).

**→ 1~4 모두 끝남(2026-10-27 확인).** 3의 멀티스레딩은 위 "구조 문제"대로 방향을 바꿔 끝냈다. 남은 확인된 부재는 입력
액션 위의 **매핑 컨텍스트·홀드/탭 인터랙션**(Unreal Enhanced Input의 Mapping Context·Trigger, Unity Input System의
Interaction) — `grep -rliE "mapping_?context|InputContext|hold_?time|tap_?threshold" crates --include=*.rs` → 0.
**→ 그것도 닫힘(2026-10-27, `[input.contexts]` + `interaction`; 위 "입력 액션 맵" 행).** 같은 grep이 이제
`bsengine-input/src/actions.rs`(`InputContext`)와 스크립팅의 `ops.rs`·`plugin.rs`를 찾는다.

## 현재 남은 작업 (2026-09-28, 전부 grep으로 부재 확인함)

master `bf2c649b` 기준. 열린 PR·이슈 0개, 소스 TODO/FIXME 0개, 워크스페이스 2,176 +
에디터 949 테스트 통과, Windows·Linux·macOS 3플랫폼 CI 초록. 2026-09-22 표의 항목은 전부
닫혔고(#1888·#1893·#1899), 아래 세 줄은 #1895~#1899를 하면서 드러난 다음 격차다.

### 코드에 없는 것 (확인 명령 포함)

| 항목 | 확인 | 메모 |
|---|---|---|
| **macOS FSEvents rename 페어링** | 백엔드 측정 테스트 2개만 macOS `#[ignore]` | #1888: 엔진이 더는 백엔드의 짝맞춤에 의존하지 않음 — 파일 identity(inode)로 잃어버린 반쪽을 재구성. 런타임 복구 테스트 2개 + 실백엔드 rename 테스트 1개를 macOS에서 다시 켬. 아래 절 참조 |
| ~~텍스처 스트리밍 2단계(거리 기반 목표 밉·메모리 예산·퇴거)~~ | `grep -rn "wanted_base\|budget_bytes" crates/` | 2026-09-26 구현(아래 "텍스처 스트리밍 2단계" 절): 카메라 거리·화면 크기 기반 목표 밉, `[render]` 예산·밉 바이어스, 예산 초과 시 퇴거, 프로파일러 스탯. 디스크에서 스트리밍(체인을 RAM에 둠)은 여전히 없음 |
| ~~단일 실행 파일~~ | `grep -rn "BSEMBED1\|PackageMode::Single" crates/` | 2026-09-28 구현(아래 "단일 실행 파일" 절): `--mode single`이 아카이브(매니페스트 포함)를 exe 꼬리에 임베드, macOS는 옆에 |
| ~~**스카이박스·터레인이 `TextureCache`를 안 거침 → `release_pixels` 기본 off**~~ | `grep -n "&tex.data" crates/bsengine-render/src/plugin.rs crates/bsengine-app/src/terrain.rs` → 0 | 2026-09-28 닫힘, 두 PR: #1901이 둘을 `TextureCache::upload`로 돌리고(스카이박스는 GPU→GPU 복사 + 세대 카운터), 그다음 PR이 기본값을 `true`로(Unity의 Read/Write Enabled 반대). 아래 "`release_pixels` 기본값 on"·"스카이박스·터레인 레이어가 `TextureCache`를 거친다" 절. **2026-09-28 사용자 결정: 아래 세 항목을 이 순서로 하나씩** |
| ~~**디스크 밉 읽기가 동기**~~ | `grep -n "levels_from(base)" crates/bsengine-rhi-wgpu/src/texture.rs` → 0(`PendingRead`·`poll_reads`) | 2026-09-28 닫힘(아래 "디스크 밉 읽기 비동기" 절): 올리기는 새 레벨 하나만 워커 스레드에서 읽어 도착한 프레임에 GPU 복사+쓰기로 재구성, 내리기는 디스크·CPU 없이 GPU 복사. 릴리스 측정치는 그 절에 |
| ~~**텍스처 압축/포맷 변환 없음**~~ | `grep -rn "TextureFormat::Bc1\|TEXTURE_COMPRESSION_BC" crates/bsengine-rhi-wgpu/src/` → `texture.rs`·`surface.rs`·`profiler.rs` | 2026-09-28 닫힘(아래 "텍스처 압축" 절): 임포트 세팅 `compression: None|Bc1|Bc3`(기본 None), texpresso(순수 Rust) 클러스터 핏으로 업로드 때 인코드, 압축 체인은 밉 캐시(`BSMIPS02`, 인코딩 태그)에 저장해 한 번만 인코드, `TEXTURE_COMPRESSION_BC` 없는 디바이스·4의 배수 아닌 이미지는 RGBA8 폴백(경고). 2026-11-02 **BC7** 추가(`compression: Bc7`, `block_compression` CPU 인코더 = ISPC 커널의 Rust 포팅). ASTC/ETC2(모바일)는 여전히 없음 |

**순서(2026-09-28, 사용자 "하나씩 순차"):** 공유 GPU 사본 → 디스크 읽기 비동기 → 텍스처 압축. 앞의 둘이 작고
스트리밍 경로를 정리하며, 압축은 `TextureAsset.data`가 담는 것과 밉 캐시가 저장하는 것을 바꾸므로 정리된 기반 위에.

### 플랫폼 — 무엇이 검증됐고 무엇이 안 됐나

**검증됨(매 PR)**: Windows·Linux(Ubuntu)·macOS 3종에서 빌드, 전체 테스트, E2E 리플레이,
패키징, 그리고 **실제 창이 열리고 프레임이 그려지는지**(#1869의 `window_smoke.rs`).

**실제 하드웨어로 검증됨 (2026-10-29, Windows 한 대, 모든 조합이 `WGPU_BACKEND`·`WGPU_ADAPTER_NAME`으로 고정됨)**:
RTX 3060(드라이버 2026-03)과 Ryzen 7900X3D의 내장 Radeon(드라이버 2024-08, 이어서 2026-10) 각각의 Vulkan·D3D12에서
전체 테스트(`--no-fail-fast`)와 E2E 리플레이 12개를 돌렸다.

| 조합 | 결과 |
|---|---|
| RTX · Vulkan / RTX · D3D12 | 전부 통과 (워크스페이스 2,809 · 에디터 356 · 리플레이 12/12) |
| Radeon · Vulkan | 통과 (렌더 크레이트의 테스트 3개가 병렬 실행에서만 실패, `--test-threads=1`에서는 92/92. 원인은 확인하지 못했다) |
| Radeon · D3D12 | 실시간 GI 테스트 9개 실패였다가 **2026-10-30 해결(아래)**. 그 밖의 병렬 실행 실패는 로그에 `DEVICE_REMOVED`(0x887A0005)와 메모리 부족이 찍힌 것들이고, 단독 실행에서는 모두 통과 |

- ⚠️ **기본 선택은 Vulkan + 외장 GPU**다(`PowerPreference::None`이 고른다). 환경 변수 없이 로컬에서 돌린 지금까지의 모든
  실행은 RTX · Vulkan이었으므로, D3D12 · AMD · 내장 GPU는 **변수로 지정하지 않으면 한 번도 실행되지 않는다.**
  이름만 지정하면(`WGPU_ADAPTER_NAME=AMD`) 백엔드는 Vulkan이 골라진다.
- **해결됨(2026-10-30) — 원인은 naga의 루프 바운딩이었다.** naga는 모든 루프에 64비트 카운터를 넣어 무한 루프를 정의된
  동작으로 만드는데(`ShaderRuntimeChecks::force_loop_bounding`), 그 카운터가 든 셰이더를 DXC가 이 GPU용으로 잘못 컴파일했다.
  실시간 GI 업데이트 셰이더만 그것을 끄고 만든다(`realtime_gi::build_pipelines`). 경계 검사는 그대로 둔다. 그 대신 셰이더의
  모든 루프가 스스로 끝나야 하는데, 데이터에 따라 끝나는 루프는 BVH 순회 하나뿐이다. 그래서 `trace.wgsl`은 부모보다 뒤에 있는
  자식만 따라가고 스택 32칸을 넘지 않는다(`a_tree_walk_follows_only_forward_children`). 끄기만 바꿔 Radeon · D3D12가 30/30
  통과했고, 다시 켜면 9개가 실패한다. 경계 검사만 끄면 여전히 실패한다. 아래는 해결 전에 남긴 기록이다.
- (해결 전 기록) **Radeon 내장 GPU + D3D12 + DXC에서 실시간 GI가 틀린다.** 닫힌 상자 안에서 쏜 광선의 약 68%가 벽을
  놓친다(용광로 테스트가 0.4 대신 68.4를 읽는다. 하늘이 100). `WGPU_DX12_COMPILER=fxc`에서는 30/30 통과, 같은 GPU의
  Vulkan·RTX의 D3D12에서도 통과. **드라이버 문제가 아니다**: 2024-08판과 2026-10판(32.0.21045.16010)에서 숫자가
  소수점까지 같다. 좁혀진 것: 바운스 항(`eval_probe_sh_at`)을 같은 광선 루프에서 호출하면 BVH 순회가 틀려지고, 그 항을
  버퍼 한 칸 읽기로 바꾸면 첫 갱신이 맞는다. 효과가 없었던 우회 6가지: 공유 메모리 쓰기를 원소별로, 광선 회전 제거, 유한 `t_max`,
  재배치 순회 제거, 계수 배열을 변수 9개로, 동적 `vec4` 인덱스를 `select`로. 라이트맵 베이크(바운스 항 없음)는 같은
  조합에서 통과한다. 재현: `WGPU_BACKEND=dx12 WGPU_ADAPTER_NAME=AMD cargo test -p bsengine-rhi-wgpu --test realtime_gi
  -- --test-threads=1`. CI의 D3D12는 WARP뿐이라 이 조합은 CI가 볼 수 없다.
- **SSGI 깊이 피라미드(2026-11-05)**: 고정 보폭 행진 → Hi-Z(HDRP depth pyramid·Unreal HZB·Godot). `steps`는 이제 읽기 횟수, 기본 48 × 보폭 0.1(도달 거리 4.8 그대로). 릴리스 Radeon iGPU 1080p: 절반 해상도 39~42 → 20.5 ms, 전체 132 → 58 ms(아래 RTX 3060 수치는 그 전 것). 형태 인자 수치 적분과 3% 이내(`the_trace_lights_the_floor_by_the_form_factor`). `thickness`는 2026-11-05부터 월드 단위(기본 0.25): NDC였을 때 기본 0.002가 거리 9쯤에서 약 1.6 단위라 폭 1.0 기둥이 30%, 폭 0.1이 5배 밝았음 → 폭 1.0 +3%, 폭 0.1 1.65배. 확인: `grep -n "fn view_distance" crates/bsengine-rhi-wgpu/src/post_process.rs`
- **SSR 깊이 피라미드(2026-11-06)**: SSGI와 같은 `hiz_trace_wgsl!` 추적. `steps`는 읽기 횟수(기본 32 × 0.25 → 40 × 0.2, 도달 거리 8 그대로), `thickness`는 월드 단위(기본 0.002 NDC → 0.25). 피라미드는 불투명 패스 전에 prepass 깊이로 만듦. 레이는 법선이 아니라 반사 방향을 따라 띄움(법선으로 띄우면 평행 이동된 레이라 거울상이 2픽셀 위로 어긋남). 거울상 위치는 기하 계산과 1.5픽셀 이내(`a_reflection_lands_where_the_mirror_image_is`). 거칠기·방향상 반사가 보일 수 없는 픽셀은 추적 생략. 릴리스 Radeon iGPU D3D12 1080p, prepass·피라미드 포함 비용: 거울 바닥 34 → 10 ms, 거친 바닥 34 → 4.7 ms. 확인: `grep -n "hiz_trace_wgsl" crates/bsengine-rhi-wgpu/src/post_process.rs`
- **성능(릴리스, RTX 3060, 1080p)**: SSGI 1.76 ms(Vulkan) · 1.82 ms(D3D12), SSR 1.19 · 1.78 ms, **실시간 GI(4096 프로브 ×
  64 광선) 2.13 ms · 6.42 ms — D3D12가 3배 느리다**고 적었으나, 2026-10-30에 백엔드를 번갈아 다시 재니 3배는 재현되지 않았다
  (첫 실행들은 GPU 클록 탓에 들쭉날쭉하다). 프로파일러가 이제 GI 패스를 잰다(`realtime_gi`). 같은 장면에서 GI 패스는 1.50 ms
  (Vulkan) · 2.34 ms(D3D12)였고, 그중 루프 바운딩이 양쪽 다 약 4분의 1이었다. 위의 해결 뒤에는 **프레임 1.57 · 2.51 ms, GI 패스
  1.13 · 1.91 ms**다. 남은 1.7배는 셰이더 코드 생성 차이다. 경계 검사(D3D12만 켜짐, Vulkan은 `robustBufferAccess2`에 맡김)가
  그중 0.2~0.3 ms이고, 나머지는 DXC와 NVIDIA SPIR-V 경로의 차이다. GI와 무관한 프레임당 CPU 비용도 D3D12가 0.3 ms 더
  든다(GI 없이 0.53 · 0.79 ms). GPU 라이트맵 베이크 0.10 s · 0.15 s, CPU는 0.18 s.
- **오디오**: 실제 장치로 확인했다. 소리 클록이 비디오 화면을 실시간으로 맞추고(`with_a_device_the_sound_paces_the_pictures`가
  장치가 있는 가지를 탔다), CI에서 꺼 둔 Windows 오디오 테스트 2개(`--ignored`)도 통과한다.
- 창 모드에서 GPU 표면을 못 만들면 이제 이유를 남기고 0이 아닌 코드로 끝난다(이전에는 경고 뒤 검은 창으로 돌다가 0으로 종료).
- 테스트 도우미 6곳(`cloth`·`terrain`×2·`terrain_brush`·`skinning`·`gltf`)은 자기 인스턴스를 만들어 이 환경 변수를 무시했다.
  2026-10-30부터 렌더러와 같은 `surface::new_instance`·`pick_adapter`를 쓴다. `WGPU_ADAPTER_NAME=AMD`로 돌리면 네 묶음
  모두 Radeon을 고른다. 없는 이름은 다른 GPU로 넘어가지 않고 후보 목록을 담은 오류가 된다.

**미검증**: ⚠️ **HDR 출력의 실제 신호**(이 모니터는 HDR을 지원하지 않아, 요청하면 SDR로 돌아가는 경로만 확인됨),
Linux의 실제 GPU(Ubuntu CI는 Xvfb + lavapipe), macOS의 실제 GPU, **Wayland**. 모바일·콘솔 없음.

### 이미 닫혔지만 아래 옛 절들이 "없음"이라 적고 있는 것

`grep`으로 존재 확인함 — **아래 날짜 절의 서술을 믿지 말 것**:
네트워킹 RPC(11파일) · 풀바디 IK(4) · 데칼(11) · 천/소프트바디(3) · SSR(8) ·
캐스케이드 섀도우(18) · 씬 스트리밍(6) · **GPU 스키닝(#1884, `rhi-wgpu/src/skinning.rs`)** ·
**텍스처 밉 스트리밍 1단계(#1885, `TextureImportSettings::streaming`)**.

**에셋 의존성 그래프 — 데이터·질의(2026-09-25, #1886).** 세 엔진 조사: Unity는 `AssetDatabase.GetDependencies`
(의존만, 역참조 뷰어 없음), Unreal은 Reference Viewer(참조자 ← 에셋 → 의존 그래프), Godot 4는 Dependency
Editor + View Owners + Orphan Resource Explorer. 수렴점은 **에셋별 의존/참조자 + 아무도 안 쓰는 에셋 목록**이라
그것을 먼저 넣었다. 새 워커를 짜지 않고 **패키저의 정적 걷기(`bsengine_asset::cook`)가 이미 따라가던 참조를
`(참조자, 에셋)` 간선으로 남기게** 했다(첫 방문에만 기록하면 "누가 쓰나"가 큐 순서에 따라 달라짐). 같은 걷기라
인스펙터의 "Not reached from the entry scene"은 정확히 "패키지 빌드에 빠진다"와 같은 뜻이다. `cook_project`가
`project.toml`의 `entry_scene`·`extra_assets`를 읽어 에디터·MCP가 런타임의 매니페스트 타입 없이 같은 걷기를
쓴다.

**비주얼 스크립팅 1단계 — 모델과 컴파일러(2026-09-25, #1889).** 사용자가 "만들자"를 택했고(비교 문서 아래 5절의
"AI-native와 어긋난다"는 판단은 그대로 남긴다), 셰이더 그래프 선례를 그대로 따랐다: `.scriptgraph.ron` 노드 그래프를
**런타임이 이미 읽는 `.js`로 컴파일**한다. 런타임·핫리로드·패키저·`api.d.ts`·MCP 도구는 한 줄도 안 바뀌고, 생성된
텍스트가 1급이라 에이전트가 읽고 고친다. 세 엔진 조사: Unreal Blueprint·Unity Visual Scripting·Godot 3 VisualScript
(4에서 제거)가 모두 **흐름 포트 + 데이터 포트, 이벤트 노드, Branch/Sequence, 변수, 엔진 API 호출**로 수렴한다 — 그것이
노드 집합이다(`OnStart`/`OnUpdate`/`OnKeyPressed`/`OnCollision`, `Branch`, `Sequence`, `Literal`, `SelfEntity`,
`GetVar`/`SetVar`, `Call(op)` 44개, 산술·비교·논리, `Vec3Make`/`Vec3Split`). 갈리는 건 실행 방식(Unreal 컴파일, Unity
인터프리트)이고 우리는 컴파일. 런타임이 엔티티당 `onUpdate(self)` 하나만 부르므로 모든 이벤트를 거기서 분기한다
(`OnStart`=첫 프레임 가드, `OnKeyPressed`=`isKeyPressed` 검사, `OnCollision`=첫 프레임에 콜백 등록). 컴파일 출력은
사람이 쓴 것처럼 읽히도록 **통째로 핀 고정**했고, 생성된 JS가 실제 V8에서 엔티티를 움직이는 것을 `bsengine-scripting`
테스트가 확인한다.

**비주얼 스크립팅 2단계 — Script Graph 패널(2026-09-25, #1890).** 셰이더 그래프 패널과 같은 뼈대(툴바·Painter 캔버스·
포트 히트테스트·컴파일러의 포트 표로 연결 허용/거부)에 스크립트 그래프에만 있는 둘을 더했다: **출력 포트가 여럿인 노드**
(`Branch`의 흐름 둘, `Vec3Split`의 값 셋)라 출력도 입력처럼 행으로 배치하고, **인라인 파라미터**(리터럴 값·키 이름·변수
이름·비교 연산자)를 선택한 노드의 편집 행과 변수 목록에서 고친다. 흐름 출력은 Blueprint처럼 한 곳으로만 이어지며 두 번째
연결은 첫 번째를 대체한다(컴파일러의 `AmbiguousFlow`와 같은 규칙). Compile은 `bob.scriptgraph.ron` 옆에 `bob.js`를 쓴다.
`egui`가 스크롤 영역 밖 위젯을 그리지 않아 44개 호출 메뉴는 데이터로 단언했다. 이로써 **비교 문서 표에 단일 실행 파일만
남았다.**

**비주얼 스크립팅 3단계 — 루프·타이머·스코프 검사(2026-09-26).** 1단계가 남긴 노드 격차를 Blueprint의 이름 그대로
닫았다: `ForLoop`(first..last, `body`/`completed`/`index`), `WhileLoop`(Blueprint의 폭주 루프 가드처럼 한 프레임
`LOOP_LIMIT`=100,000회에서 로그를 남기고 끊는다 — 한 프레임은 다른 모든 엔티티의 스크립트가 기다리는 V8 틱이라
Blueprint의 백만보다 낮게), `Delay`(프레임 수, `Bsengine.setTimeout`으로 다음 프레임에 이어짐), `OnInterval(초)`
(모듈 레벨 누산기에 `getDeltaTime`을 더해 주기마다 실행), HUD 문자열용 `ToText`/`Concat`. `Call` 표는 44→68개
(방향 벡터·속도·질량·타이머·카메라 FOV·재질 등, 각각 프렐류드의 시그니처를 확인해 넣음). **`OnCollision`의 `other`와
`ForLoop`의 `index`는 그 흐름 안에서만 존재하는 값**이라, 밖에서 읽으면 생성된 JS가 첫 프레임에 ReferenceError를
내던 것을 컴파일 시 `GraphError::OutOfScope`로 막았다(컴파일러가 콜백·루프 본문을 쓰는 동안 스코프 스택을 유지하고,
흐름 노드 인자와 식 피연산자 두 경로 모두에서 검사 — 1단계에서 한쪽만 검사한 뮤테이션이 살아남았던 그 두 경로).
`bsengine-scripting`의 E2E는 고정 0.25s 클럭에서 for 본문이 프레임당 3번, 2프레임 딜레이가 정확히 두 번째 프레임에,
0.5s 인터벌이 두 프레임에 한 번(세 번째 프레임엔 안) 도는 것을 잰다.

**비주얼 스크립팅 4단계 — 캔버스 팬/줌과 MCP 도구(2026-09-26).** 패널에 `View{pan, zoom}`을 두어 노드 `position`
(그래프 좌표, 파일에 저장)과 화면 좌표를 분리했다 — 스크롤했다고 파일이 바뀌면 안 된다. 세 엔진 조사: 휠 줌은
Blueprint·Unity VS가 맨 휠, Godot은 Ctrl+휠; 팬은 Blueprint 우클릭 드래그, Unity·Godot 가운데 버튼 드래그. **수렴점은
"휠은 포인터를 중심으로 줌, 주 버튼이 아닌 드래그는 팬"**이라 맨 휠(+Ctrl/핀치)로 줌하고 보조·가운데 버튼 모두
팬한다. 노드 드래그는 화면 거리가 아니라 그래프 거리로 움직이고(200%에서 두 배 멀리 가면 안 됨), 포트 히트 반경은
줌에 비례, **Fit**(Blueprint Home / Unity F)은 전체 노드를 화면에 넣되 1:1 이상으로 키우지 않는다. 팬 뒤에 추가한
노드는 원점이 아니라 보고 있는 곳에 놓인다. MCP `script_graph_compile {game, path}`는 패널의 Compile과 같은 일을
에이전트에게 준다: `.scriptgraph.ron`을 컴파일해 옆에 `.js`를 쓰고 JS를 돌려주며, 그래프 오류면 아무것도 안 쓰고
노드·포트를 지목한다. 도구 설명이 RON 형식·노드 종류·포트와 **`OPS` 표에서 생성한 호출 68개의 시그니처**를 담아
에이전트가 텍스트 없이 그래프를 저작할 수 있고, 표에 op를 더하면 설명도 따라온다(테스트가 대조).

**macOS 워처 — rename 재구성(2026-09-25, #1888).** #1871/#1872가 남긴 문제는 FSEvents가 같은 디렉터리 rename의
옛 경로 이벤트를 실행마다 다르게 떨어뜨리는 것이었고, 기록기는 디바운서가 짝지은 `[from, to]`만 봤다. 추측으로
CI를 한 번 더 돌리는 대신 **백엔드와 무관한 메커니즘**을 넣었다: 워처가 감시 대상 파일을 `file_id::FileId`(inode/
파일 인덱스 — rename에도 변하지 않는 유일한 것)로 기억하고, 경로 하나짜리 이벤트의 identity가 이미 다른(이제 없는)
경로에 있었다면 그것이 옛 반쪽이 사라진 rename이다. 지워진 경로는 잊어서 재활용된 inode가 옛 파일로 오인되지 않게
했다. **모든 플랫폼에서 재현되는 테스트**가 디스크에서 rename한 뒤 드레인에 `Create(new)` 하나만 손으로 먹여 사이드카
이동과 `former_paths`를 단언한다. 백엔드의 짝맞춤을 *측정*하는 테스트 2개는 FSEvents의 사실이므로 macOS에서 그대로
ignore; 엔진의 성질을 보는 3개는 다시 켰다 — macOS CI가 그 답이다.

**에셋 의존성 그래프 — 시각화(2026-09-25, #1887).** Unreal Reference Viewer 배치 그대로: 선택한 에셋을
가운데, 참조자를 왼쪽 열, 의존을 오른쪽 열에 놓고 선으로 잇고, 노드를 클릭하면 그 에셋으로 재중심(선택이
`select_asset`을 지나므로 인스펙터도 따라온다). Unreal 기본값처럼 **한 단계**만 — 프로젝트 전체 그래프는
털뭉치이고 한 에셋에 대한 질문은 이웃으로 답이 난다. 아래에 Godot Orphan Resource Explorer 격인 "Unreferenced"와
"Missing"(참조자 → 없는 파일) 목록. 그래프는 패널이 처음 열릴 때·Refresh·**씬 저장 후**에만 다시 걷는다
(`asset_graph_refresh` 플래그 — 스냅샷을 버리는 대신 플래그라 새 그래프가 올 때까지 옛 것을 그린다).
`render_frame`이 Bevy 파라미터 천장에 있어 그래프도 `InspectorState` 안에 산다([[project_editor_panel_registration]]
제약과 같은 이유). 이로써 **비교 문서 표에서 macOS FSEvents·비주얼 스크립팅·단일 실행 파일만 남았다.**

**텍스처 스트리밍 1단계(2026-09-24, #1885).** 사이드카의 `streaming: true`(Unity의 텍스처별
"Streaming Mipmaps", Unreal "Never Stream"의 반대; Godot 4엔 없음)가 켜진 텍스처는 로드 시
**최대 변이 64px 이하인 밉만 GPU에 올리고**, 큰 레벨은 이후 프레임당 하나씩 들어온다
(`stream_textures`, 텍스처 간 라운드로빈). wgpu 텍스처는 선언한 모든 밉을 할당하므로 "부분
상주"는 플래그가 아니라 **상주 레벨만큼의 크기로 만든 텍스처 오브젝트**이고, 레벨이 들어오면
오브젝트·뷰·바인드 그룹을 다시 만든다(Unreal과 같은 재할당 방식). 256² 텍스처가 341KiB 대신
21KiB로 시작하는 것을 프로파일러 크기로 단언했고, 픽셀 테스트는 **바인드 그룹을 갱신하지 않는
뮤테이션**(풋프린트 테스트는 전부 통과하지만 화면은 영원히 흐릿함)을 잡는다. ⚠️ 에셋 코퍼스의
이미지는 전부 합쳐 1KiB 미만이라 **필요가 측정된 게 아니라 사용자가 "구현"을 고른 것**이다.
2단계(카메라 거리 기반 목표 밉·메모리 예산·퇴거·`project.toml` 설정)는 위 표에 남겨 뒀다.

**텍스처 스트리밍 3단계 — 디스크에서(2026-09-27).** 1·2단계는 밉 체인 전체를 RAM에 뒀다(이미지의 1.33배, 그것도
`Assets<TextureAsset>`의 원본 픽셀과 별도로). 세 엔진의 수렴점: Unity는 Library의 임포트 사본, Unreal은 쿡된 `.ubulk`,
Godot은 `.godot/imported/`의 `.ctex` — **밉이 전부 들어 있는 쿡 파일을 디스크에 두고 레벨을 필요할 때 읽으며, 디코드는
임포트 때 한 번**. 구현: 스트리밍 텍스처를 처음 올릴 때 계산한 체인을 `<프로젝트>/.bsengine_cache/mips/<blake3(픽셀+크기)>.mips`
(헤더 + 레벨별 (w,h,offset,len) 표 + 원시 RGBA)로 쓰고, 레지스트리는 **체인을 RAM에 전혀 두지 않는다** — 레벨을 올리고
내릴 때마다 필요한 레벨을 파일에서 읽는다(내리는 레벨의 합은 새 레벨의 1/3이라 읽기도 그만큼). 파일 이름이 내용 해시라
같은 이미지는 파일 하나를 공유하고 재임포트는 새 파일을 얻는다(옛 파일은 썸네일 캐시처럼 남는다). 캐시 디렉터리는
`WgpuRHIPlugin`이 `ProjectDir`(없으면 cwd) 아래로 정하고, 못 쓰는 곳(읽기 전용 설치)이면 한 번 경고하고 RAM으로
되돌아간다; 디렉터리를 안 정한 레지스트리(테스트·터레인·glTF 하네스)는 이전처럼 RAM. 파일이 도중에 사라지면 raise는
거부되고 상주는 그대로다. 관측: `chain_ram_bytes`(캐시면 0, 아니면 체인 전체 — "절약"을 믿지 않고 잰다),
`mip_cache_file`. 테스트는 파일 하나·RAM 0·GPU 풋프린트 동일, 같은 픽셀 재사용(mtime 불변)·다른 픽셀 새 파일, 파일의
128 레벨을 덮어쓴 뒤 raise가 그 바이트를 읽는 것, 파일 삭제 후 raise 거부, 디렉터리 불가 시 RAM 폴백, 잘못된 파일 재작성.
`Assets<TextureAsset>`의 원본 픽셀은 핫리로드 핸들이 붙들고 있어 그대로 — 다음 단계가 있다면 그것.

**`release_pixels` 기본값 on(2026-09-28).** 스카이박스·터레인이 캐시를 거치게 된 뒤(아래 문단) 남은 마지막 단계. Unity는
Read/Write Enabled가 기본 off — 업로드 뒤 CPU 사본을 버린다 — 이고 저자가 켜야 남는다. 여기서도 `TextureImportSettings::
release_pixels`의 기본을 `true`로: 사이드카가 없는 파일, 필드가 생기기 전에 쓴 사이드카(`#[serde(default = …)]`가 필드 기본을
줌 — "옛 동작"이 아니라 Unity의 선택) 모두 업로드 뒤 해제. `false`로 쓰면 유지(CPU에서 읽는 이미지용 — 터레인 스플랫맵이
동시에 머티리얼 텍스처인 경우). `raw()`(메모리 바이트 업로드)는 해제할 에셋이 없으니 그대로 off. 핀된 RON 문자열 두 곳·옛
사이드카 테스트·캐시 테스트의 전제("기본은 유지" → "기본은 해제, false면 유지")를 바꿈. 이로써 위 표의 첫 줄이 닫힌다.

**스카이박스·터레인 레이어가 `TextureCache`를 거친다(2026-09-28).** #1897이 `release_pixels`를 옵트인으로 둔 이유 하나를
지운다. 스카이박스는 자기 `AssetSlot`으로 이미지를 요청해 `tex.data`를 `set_skybox_from_rgba`로 올렸고, 터레인은 레이어 4장을
자기 슬롯으로 받아 `load_with`로 올렸다 — 머티리얼이 같은 이미지를 먼저 올려 픽셀을 해제하면 둘은 빈 버퍼를 만났다. 이제 둘 다
`TextureCache::upload(path)`(공개로 승격)로 **캐시가 소유한 하나의 GPU 사본**의 id를 받는다. 스카이박스는 그 레지스트리 객체를
`set_skybox_from_texture`로 **GPU→GPU 복사**해 자기 텍스처(sRGB·자체 샘플러: 가로 Repeat·극 Clamp)를 만든다 — 레지스트리
뷰 위에 바인드 그룹을 만들면 핫리로드·스트리밍으로 객체가 바뀔 때 옛 객체를 붙들고 계속 그리기 때문. 그 변경을 알기 위해
`GpuTextureRegistry`에 **텍스처별 세대 번호**(`generation(id)`: 리로드·레벨 in/out마다 새 번호, 다른 텍스처엔 무영향)를 두고
`sync_skybox`가 매 프레임 비교해 다시 복사한다; 에셋 이벤트를 듣던 `rebuild_modified_skybox`는 사라졌다. 레지스트리 텍스처는
`COPY_SRC`를 얻었다. 터레인 스플랫맵은 CPU에서 블렌드 가중치로 읽는 **데이터**라 슬롯을 유지하고 아무도 업로드·해제하지
않는다(같은 파일이 머티리얼 텍스처이기도 하면 경고 후 포기). ⚠️ 옛 스카이박스 테스트 5개는 `PendingSkybox` 내부(슬롯·핸들)를
봤는데 그 기계가 없어져, **공유 디바이스 위 실제 오프스크린 서피스**(`WgpuSurface::offscreen_for_testing`, 디바이스 예산 0)에서
`has_skybox`·`loaded_skybox_path`·업로드 횟수·세대를 관측하도록 다시 썼다 — "중간 전환 시 옛 요청 포기"는 캐시 설계에서
구조적으로 무의미해졌고(둘 다 캐시에 남지만 화면엔 `SkyboxPath`가 원하는 것만), 대신 "전환 뒤 되돌리면 재업로드 없이 복사"를
잰다. 기본값 뒤집기(Unity의 Read/Write 반대 = 해제 on)는 다음 PR.

**디스크 밉 읽기 비동기(2026-09-28).** 남은 작업 ②. 3단계(#1895)의 `set_residency`는 프레임 스레드에서 캐시 파일을 열어
상주 레벨 전부를 읽었고(올리기), 내리기도 작은 레벨들을 다시 읽어 재업로드했다. Unreal은 밉당 비동기 IO 요청을 내고 도착한
프레임에 업로드, Unity는 백그라운드에서 로드해 적용 — 그대로 따랐다. `raise_residency`는 캐시 파일이면 **새 레벨 하나만**
워커 스레드(`PendingRead`: 스레드 하나, `read_exact` 하나; 결과는 `Arc<Mutex<Option<…>>>` 슬롯 — 레지스트리가 리소스라
`Receiver`는 `!Sync`)로 읽기 시작하고 즉시 돌아온다. 상주는 그대로이고 읽기 중인 텍스처는 `step_streaming`·raise·lower가
전부 건드리지 않는다(읽은 레벨이 요청 당시 상주에 착륙해야 하므로). `poll_reads`가 프레임마다(`stream_textures`가 `set_wants`
전에) 도착한 바이트로 객체를 재구성한다. **재구성(`rebuild_object`)은 새 레벨 하나만 쓰고 옛 객체가 이미 가진 레벨은
GPU→GPU 복사**(#1901의 `COPY_SRC`) — 그래서 **내리기는 디스크도 RAM도 전혀 안 읽고**, RAM 체인의 올리기도 전체 재업로드가
아니라 레벨 하나 쓰기가 됐다. 실패한 읽기(파일 없음)는 경고 후 상주 유지·재요청 가능. 관측: `disk_reads() -> (횟수, 바이트)`
(착륙 시 카운트), `has_pending_read`, 테스트 전용 `read_level0_for_testing`(GPU 레벨 0을 읽어 파일에서 변조한 바이트가 실제로
GPU에 올라갔는지 확인). 테스트: 요청 직후 상주 불변·중복 요청 거부·착륙 후 (1, 128²·4) 읽기·GPU 바이트 = 파일·내리기 0 읽기·
복사된 64 레벨 = 원본·파일 삭제 시 실패 처리; 렌더 플러그인은 자기 프레임만으로 캐시 파일 텍스처를 완전 상주까지(읽기 정확히
2회). 뮤테이션 A1~A7. **릴리스 측정(2048², 레벨0 16MiB, NVMe, `measure_raise_cost_from_a_cache_file`)**: 옛 경로가 체인 전체
22.4MB를 프레임 스레드에서 읽는 데 **6.6ms**(base 0으로 올릴 때 그렇게 읽었다; 그 위에 전 레벨 재업로드). 새 경로는 요청이
프레임 스레드에서 **46~97µs**, 레벨은 워커에서 1.3~5.4ms 뒤 도착, 착륙(레벨 하나 `write_texture` + GPU 복사)이 프레임
스레드에서 **0.2~1.7ms**(가장 큰 레벨 1.70ms). NVMe에서도 프레임당 ~5ms를 덜고, 느린 디스크에선 프레임이 읽기를 기다리는
일 자체가 없어진다. ⚠️ 테스트 디바이스의 2D 한계가 2048이라 4096²는 만들 수 없다(첫 측정이 그것으로 실패).

**텍스처 압축 — BC1/BC3(2026-09-28).** 남은 작업 ③, 셋 중 마지막. 세 엔진 모두 임포트 때 압축하고 런타임은 블록을 그대로
올린다(Unity: 플랫폼별 DXT/BC7/ASTC, Unreal: DXT1/DXT5/BC7, Godot: `.ctex`에 S3TC/ETC2). 그대로 따르되 데스크톱 wgpu가 주는
`TEXTURE_COMPRESSION_BC`만: 임포트 세팅에 `compression: None | Bc1 | Bc3`(`.meta`·Inspector 콤보·MCP `asset_import_settings`),
**기본은 None** — 픽셀 테스트·E2E가 정확한 텍셀을 단언하고, Unity도 압축은 플랫폼 기본이지 파일 기본이 아니다. 인코더는
**texpresso**(libsquish의 순수 Rust 포팅; ISPC(intel_tex_2)도 C++(basis-universal)도 빌드에 안 들어옴) 클러스터 핏 + rayon —
품질 쪽을 고른 건 결과가 디스크에 캐시돼 이미지당 한 번만 치르기 때문. **밉 체인은 RGBA8로 만든 뒤 레벨마다 인코드**(압축된
이미지의 밉은 블록 아티팩트의 블러). 압축 체인은 **스트리밍 여부와 무관하게 항상 밉 캐시에 저장**(`BSMIPS02`: 헤더에 인코딩
태그, 파일명 해시에도 태그 — 같은 이미지의 RGBA8 체인과 BC1 체인은 다른 파일, 4×4 이미지의 BC1과 BC3는 길이가 같아 태그가
가른다). 두 번째 업로드부터는 인코드 0회(`encodes()` 카운터). 스트리밍 올리기는 캐시 파일에서 **압축 블록을 읽어** 그대로
`write_texture`. 지원 없는 디바이스는 RGBA8 폴백(한 번 경고), **4의 배수가 아닌 이미지도 RGBA8 폴백**(이미지마다 경고; Unity가
같은 경고로 거부한다. wgpu는 BC 텍스처 레벨 0이 블록 배수가 아니면 `create_texture`를 거부). 그래서 **스트리밍 바닥**
(`Streamed::floor`): 압축 체인의 상주는 레벨 0부터 이어지는 4의 배수 레벨 중 마지막(64²면 4×4, 96²면 12×12)까지만 내려간다 —
2×2·1×1은 어떤 객체의 *밉*으로는 있어도 객체의 레벨 0은 못 된다. `set_wants`도 예산 퇴거도 그 바닥에서 멈춘다. 복사·쓰기
extent는 블록 단위로 올림(`copy_extent_for`; 2×2 밉을 2×2로 쓰면 `Copy width is not a multiple of block width`). 객체의 포맷은
업로드 때 한 번 정해 `GpuTexture::format`에 두고 재구성은 그걸 쓴다(세팅에서 매번 다시 정하면 두 검사를 같은 답으로 반복해야
함). 프로파일러 `level_bytes`가 블록 단위로 세므로 예산·풋프린트가 실제 크기(64² BC1 전체 체인 = 343블록×8B = 2,744B, RGBA8은
21,844B). 스카이박스 GPU→GPU 복사는 원본 포맷 그대로라 압축 스카이박스도 된다. 테스트: 레지스트리 단위 3개(포맷·블록 풋프린트·
폴백·인코드 횟수 / 캐시 파일 한 번 인코드·RGBA8 체인과 분리·스트리밍 올리기가 압축 블록 읽음 / 바닥·want 클램프·예산 0에서
None·66×40 폴백), 픽셀 2개(`pixels_compression.rs`: 4×4 블록 정렬 흑백 체커는 BC1이 무손실이라 **RGBA8 렌더와 채널 차 ≤ 1**을
전체 프레임에서 단언 + 메모리 1/8·1/4; 전제로 양쪽 색이 화면에 있음을 센다 — 첫 판은 카메라 z=4에서 전부 어두워 전제가 잡았다).
뮤테이션 T1~T9(T5 인코딩 태그는 처음 살아남음 — 오늘의 세 인코딩은 레벨 길이만으로 갈리므로; 태그 전용 테스트 추가).
**첫 업로드 인코드 비용(릴리스, 24스레드, texpresso 단독 측정 `scratchpad/encode_bench`)**: 클러스터 핏 512² 41ms · 1024² 138ms ·
**2048² 541ms**(BC3 482ms); 레인지 핏은 2048² 17ms. 즉 압축 텍스처 하나당 첫 실행에 최대 0.5초(+밉 체인 1/3)를 프레임 스레드에서
치르고 그 뒤는 캐시. `.bsengine_cache`는 gitignore라 클론 직후 첫 실행이 그 비용을 전부 낸다 — 텍스처 수십 장이면 수십 초.
품질을 고른 근거는 위와 같지만, 첫 실행이 문제가 되면 `encode_level`의 `Params`를 `RangeFit`으로 바꾸는 한 줄(30배 빠름,
밴딩 증가)이거나 패키징(`cook`) 때 캐시를 미리 채우는 것이 다음 단계. ASTC/ETC2(모바일 타깃 없음)는
남는다.

**BC7(2026-11-02).** BC3과 같은 16바이트/블록이지만 블록마다 8개 모드(파티션, 알파 분리/결합) 중 하나를 골라 BC1/BC3이
밴딩·얼룩을 내는 그라디언트와 섞인 색을 지킨다 — Unity "RGB(A) Compressed BC7", Unreal `TC_BC7`의 고품질 선택지. texpresso에
BC7이 없어 인코더는 **`block_compression`**(Intel ISPC 텍스처 컴프레서 커널의 순수 Rust CPU 포팅; 기본 기능을 끄고 `bc7`만 —
기본 기능은 wgpu 컴퓨트 경로로, 그 BC7 셰이더는 DXC 컴파일이 매우 느리다고 크레이트가 밝힌다; 의존성은 bytemuck뿐). 프로파일은
5단계 중 가운데 "basic"(결과가 캐시되므로), 레벨의 알파가 전부 255면 opaque, 아니면 alpha 프로파일 — 포맷과 달리 프로파일은
스캔으로 골라도 안전하다: 불투명 이미지에선 두 프로파일이 **같은 블록**을 내고(실측) opaque가 약 1/3 빠르다(2048² 릴리스
0.92~1.01 s vs 1.44 s); 알파가 있으면 alpha 프로파일이 필수(opaque는 알파를 255로 씀). 블록 행 단위로 rayon 병렬. 커널은 온전한 블록만 받으므로
체인의 작은 레벨(2×2·1×1, 12×12 아래 6×6)은 마지막 열·행을 반복해 블록으로 패딩(texpresso가 부분 블록 안에서 하는 것과 같고,
패딩이 끝점을 레벨에 없는 색으로 끌지 않는다; GPU는 패딩을 샘플하지 않음). **캐시 태그 7** — BC3과 레벨 길이가 같아 태그만이 BC3
파일을 BC7로 읽는 것을 막는다(9월에 태그를 넣을 때 예상한 바로 그 경우; 테스트가 BC3 파일이 BC7로 안 읽힘을 단언). 테스트: CPU
왕복(크레이트 디코더로 64²·12²·6²·2²·1² 그라디언트가 최대 오차 ≤ 12, BC3 바이트를 BC7로 읽으면 > 12; 섞인 색상에서 평균 오차가
BC3의 1/3 이하), 알파 그라디언트 유지·불투명 유지, 레지스트리 포맷·풋프린트 343×16B, 픽셀(`pixels_compression.rs`: 블록 체커가
RGBA8과 채널 차 ≤ 1, 메모리 1/4, 섞인 색상에서 RGBA8 대비 최대 차 BC1 69 vs **BC7 6** — Vulkan·DX12 둘 다). 뮤테이션 M1~M9: "항상 alpha 프로파일"은 출력이 같아 살아남음(시간만 다름 — 타이밍 단언은
쓰지 않음, 등가로 기록); "0으로 패딩"은 처음 살아남음 → 3×3 섞인 색상 레벨 추가(가장자리 반복이면 최대 오차 3, 0 패딩이면 93). **첫 인코드 비용(릴리스,
24스레드, `encode_level` 단독)**: 512² 71ms · 1024² 259ms · **2048² 976ms**(같은 이미지 BC1 클러스터 핏 34·124·435ms) — 캐시되므로
이미지당 한 번.

**ASTC 4x4 — 모바일 GPU(2026-11-20).** 폰 GPU에는 BC가 없어(Apple 포함 전부 ASTC; Khronos `VP_ANDROID_baseline_2021`이
`textureCompressionASTC_LDR`·`ETC2`를 필수로 요구, 기기 95.5%) 압축을 요청한 텍스처가 폰에서는 RGBA8(4~8배 메모리)로 올라갔다.
세 엔진 모두 설정 하나에 플랫폼별 형식(Godot "VRAM Compressed" = 데스크톱 S3TC/BPTC·모바일 ASTC/ETC2, Unity·Unreal은 타깃별 쿡)
→ 같은 방식: `compression: Bc1|Bc3|Bc7`은 그대로, **ASTC 디바이스에선 셋 다 ASTC 4x4**(텍셀당 1바이트, BC3·BC7과 같음).
4x4인 이유: wgpu(WebGPU 규칙)가 레벨 0이 블록 배수가 아닌 압축 텍스처를 거부하므로 Unity 기본 6x6은 2의 거듭제곱 텍스처에
못 씀(Godot도 4x4). ETC2는 넣지 않음 — Vulkan이 필요한 이 렌더러가 도는 Android 기기는 기준 프로파일상 ASTC를 가짐.
**인코더: ARM astcenc**(`ctt-astcenc` 0.6, C++을 `cc`로 빌드; 세 엔진이 쓰는 인코더 — 사용자 결정 2026-11-20, 대안
`intel_tex_2`는 vendor에 바이너리 블롭·낮은 품질). 순수 Rust ASTC 인코더는 없다. 빌드 스크립트가 x86_64·aarch64만 지원하고
인코딩은 패키징하는 호스트만 하므로 의존성은 데스크톱 호스트 한정(`astc_encoder` cfg, `crates/bsengine-rhi-wgpu/build.rs`);
폰·브라우저 빌드엔 인코더가 없다. 프리셋 medium, 64 텍셀 행 띠마다 단일 스레드 컨텍스트를 rayon 병렬(크레이트의
`rayon::broadcast` 경로는 풀 크기 고정이 필요해 안 씀; 띠 인코딩 = 한 번에 인코딩, 바이트 동일 단언).
**패키징**: `--mode android`가 BC 대신 ASTC를 미리 압축(`precook_mip_cache(.., CompressionFamily)`), 다른 모드는 BC.
**런타임**: 디바이스 기능 `TEXTURE_COMPRESSION_ASTC`를 있으면 요청; 계열 선택은 **빌드가 정함** — 데스크톱 빌드는 BC 우선,
폰 빌드는 ASTC 우선, 없으면 다른 쪽(⚠️ Android 에뮬레이터 GPU는 호스트 것이라 BC·ASTC 둘 다 있음 — BC 우선이던 첫 버전은
패키지의 ASTC를 무시하고 매 시작 BC를 인코딩했다). 인코더 없는 빌드에서 패키지에 없는 텍스처는 경고 한 번 후 RGBA8.
**캐시 태그 40/41**(ASTC linear/sRGB) — BC와 달리 astcenc는 sRGB와 선형을 다르게 인코딩하므로 sRGB가 태그와 파일 이름에 들어감.
`profiler::level_bytes`에 ASTC 4x4(16 B/블록) 추가 — 없으면 캐시 파일 길이 검사가 늘 실패. 시작 로그
`GPU block compression: BC …, ASTC …`, `[texture] block-compressed textures upload as …`.
**확인**: astcenc 왕복(채널별 PSNR > 40 dB, sRGB·선형), 띠 = 한 번, 2×2 레벨; 형식 매핑·태그·이름; 폰 패키지의 precook 파일이
레지스트리가 찾는 이름·태그 41·레벨 길이·디코드; 실제 바이너리로 `--mode loose`는 태그 1(BC1), `--mode android`는 태그 41;
GPU 테스트 2개(레지스트리 업로드·인코더 없는 폴백, 픽셀 체커 차 ≤ 1)는 ASTC 있는 GPU에서만 — 로컬(NVIDIA·AMD)은 없음,
CI macOS(Apple)에서 실행. **에뮬레이터(android-35, x86_64 릴리스)**: mini-arena 사본의 체커에 BC1 → `upload as Some(Astc)`,
대체 경고 없음, 바닥 체커가 정상; 대조군(패키저가 BC를 굽게 바꾼 APK)은 "cannot encode … uploads uncompressed" 경고.
**비용(릴리스, 24스레드)**: 2048² 밉 체인 패키징 BC1 1.13 s, ASTC 0.81 s; 파일은 ASTC가 BC1의 두 배(텍셀당 1 vs 0.5 바이트).
**mip 캐시 경로(2026-11-20 해소)**: 아카이브 빌드(pak·single·Android)는 캐시를 사용자 폴더 `<user dir>/cache/mips`에 씀(`MipCacheDirResource`; Android는 앱 내부 저장소, Unity `persistentDataPath`·Godot `user://`와 같음) — 전에는 설치 폴더(Android `game/`는 읽기 전용)에 쓰다 거부돼 패키지에 없는 압축 텍스처를 매 시작 인코딩했다. 루즈 패키지와 개발 프로젝트는 그대로 프로젝트 아래. **남음**: ASTC 4x4보다 작은 크기(6x6·8x8)는 비-2의 거듭제곱 텍스처에만 가능해 미지원.

**단일 실행 파일 — `--mode single`(2026-09-28).** 로드맵 item 55에서 의도적으로 범위 밖에 뒀던 마지막 항목. 선례는 갈린다:
Unity(`exe + Data/`)·Unreal(`exe + Content/Paks/`)은 단일 파일을 만들지 않고, **Godot만 "Embed PCK"로 `.pck`를 내보내기
템플릿 바이너리 뒤에 붙이고 끝에 오프셋+매직을 써서 실행 중인 바이너리가 자기 꼬리를 읽는다.** 사용자가 "가장 좋은 쪽"을
골라 Godot을 따랐다. 포맷(`bsengine-asset/src/embed.rs`): `[exe][game.pak][u64 offset][u64 len]["BSEMBED1"]` — 트레일러가
맨 끝이라 exe 길이를 몰라도 seek 한 번으로 찾고, 매니페스트는 pak 안에 `project.toml` 엔트리로 실어 `exe + project.toml +
game.pak` 세 파일이 **한 파일**이 된다. 매직은 있는데 오프셋이 안 맞으면 "없음"이 아니라 **오류**(깨진 빌드가 옆에 굴러다니는
파일로 다른 게임을 시작하면 안 됨). 런타임은 `current_exe()` 꼬리에서 먼저 찾고 없으면 지금처럼 옆의 `game.pak`; 매니페스트는
아카이브 엔트리 우선. 단일 빌드에서 `--package`를 돌리면 옛 아카이브를 벗겨내고 새것을 붙인다(중첩 방지). **macOS는 Godot처럼
임베드하지 않는다** — Mach-O 로드 커맨드 뒤에 바이트가 붙으면 코드 서명 검증이 깨지고 Apple silicon은 서명 불가 바이너리를
안 돌림; 옆에 `game.pak`(매니페스트 포함)으로 두 파일. Unix는 `fs::write`가 실행 비트를 떨어뜨려 원본 런타임의 권한을 복사.
테스트: embed 왕복·평범한 exe는 None·깨진 트레일러는 Err·재첨부 치환, cook 단일 모드(디렉터리에 exe 하나뿐·매니페스트가
아카이브 안·Unix 실행 비트·단일 빌드에서 재패키징), **E2E는 mini-arena를 `single`로 패키징해 그 exe로 리플레이**(옆에
`assets/`·`project.toml`·`game.pak`이 없어야 exe에서 읽었다는 증거). CI의 "모든 프로젝트 패키징" 루프에 `single` 추가.

**`.bsengine_cache` 정리 — 안 쓴 파일 스윕(2026-09-28).** 썸네일(`<blake3(경로)>-<mtime>.png`)과 밉 캐시(`<blake3(픽셀)>.mips`)는
둘 다 내용으로 키를 매겨서, 이미지를 고칠 때마다 옛 파일이 아무도 안 여는 고아로 남았다(두 캐시의 테스트가 "고아는 정리
안 함"이라고 자백하고 있었음). 세 엔진 모두 캐시가 내용 키라 같은 문제가 있고, 정책을 명시한 건 Unreal의 DDC 하나:
파일시스템 백엔드의 `DeleteUnused`+`UnusedFileAge`(일 단위, 배포 설정은 10~34일, 5.4의 삭제 전용 레거시 캐시는 8일)로
**시작 시 스윕하고, 쓰는 파일은 touch로 살린다**(Unity는 Library를 지우면 재임포트, Accelerator는 크기 기준 퇴거; Godot은
`.godot/imported/`가 그냥 자란다). 구현: `cache_sweep::sweep_unused_files(root, 14일)`이 디렉터리 바로 아래 파일 중 mtime이
한도보다 오래된 것을 지운다(하위 디렉터리 진입 없음, 없는 디렉터리는 만들지 않음). 밉 캐시는 `WgpuRHIPlugin`이 레지스트리에
루트를 주기 *전에*, 썸네일은 에셋 브라우저의 첫 `ui()`가 타일을 그리기 *전에* 한 번 스윕하므로 스윕과 읽기가 같은 파일을
두고 경합하지 않는다. 캐시 히트(`cache_chain`이 파일을 찾을 때, `read_disk_cache`가 디코드에 성공할 때)는 mtime을 갱신한다
— atime은 Windows(NTFS 기본 off)·Linux(`relatime`) 어느 쪽도 못 믿어서 Unreal처럼 mtime. ⚠️ 옛 테스트가 "같은 픽셀
재사용 = mtime 불변"으로 재사용을 관측했는데 touch가 그 관측자를 깨뜨려, **파일 끝 바이트를 바꿔 두고 살아남는지**로
바꿨다(재작성이면 원복됨). 테스트: 스윕 단위(오래된 것만·하위 디렉터리 무시·없는 루트 no-op·바이트 수), touch가 다음
스윕에서 살림, 플러그인 시작 스윕(같은 오프스크린 테스트에 합침 — 디바이스 예산), 에셋 브라우저 첫 `ui()` 스윕, 두 캐시의
히트 touch.

**에셋 브라우저 더블클릭이 그래프 편집기를 연다(2026-09-27).** Unity(Project 패널)·Unreal(Content Browser)·Godot(FileSystem
독) 모두 더블클릭이 에셋의 편집기를 여는 데서 수렴. 지금까지는 `.scriptgraph.ron`/`.shadergraph.ron`이 `.ron` 규칙 때문에
**Scene으로 분류돼 더블클릭이 씬 로드를 시도**했다. 두 종류(`AssetKind::ScriptGraph`/`ShaderGraph`, 두 부분 접미사를 `.ron`
규칙보다 먼저 검사)를 더하고, 더블클릭이 `InspectorState::request_open_asset`을 남기면 독 호스트가 `DockArea`를 그리기 전에
그 패널 탭을 띄우거나(없으면 포커스된 리프에 push) 앞으로 가져오고, 패널이 자기 접미사의 요청만 `take_open_asset_request`로
가져가 `open()`한다(스크립트 그래프는 뷰도 원점으로). 요청이 `InspectorState`를 지나는 이유: 열 패널이 아직 독에 없을 수
있고 그것을 띄울 수 있는 건 호스트뿐이라서. 테스트: 분류(접미사 대소문자·prefabs 아래에서도), 실제 `ui()`를 통한 타일
더블클릭(요청은 남고 씬 로드는 안 남, 한 번 클릭은 아무것도 안 함), 독 호스트(없으면 push·뒤에 있으면 앞으로·두 번 안 push·
주인 없는 에셋은 무시), 두 패널의 요청 소비(남의 종류는 남겨 둠, 없는 파일은 상태에 보고하고 기존 그래프 유지).

**텍스처 스트리밍 2단계 — 목표 밉과 예산(2026-09-26).** 두 엔진(Godot 4엔 텍스처 스트리밍 자체가
없음)이 수렴하는 것: **텍스처마다 화면에 그려지는 크기에서 "원하는 밉"을 구하고, 전체 메모리 예산이
그것을 덮어쓰며, 예산이 넘치면 가장 덜 필요한 텍스처의 큰 레벨부터 뺀다**(Unity mipmap streaming의
`streamingMipmapsMemoryBudget`, Unreal의 `r.Streaming.PoolSize`). 구현: `stream_textures`가 매 프레임
스트리밍 텍스처를 쓰는 엔티티마다 바운딩 구의 투영 픽셀 높이(`radius·screen_h / ((dist−radius)·tan(fov/2))`,
UV가 오브젝트에 한 번 깔린다는 Unity의 가정)를 재서 텍스처별 최대를 `set_wants`로 기록하고, 레지스트리의
`step_streaming`이 한 프레임에 한 레벨만 움직인다 — 예산 초과면 잉여가 가장 큰(=가장 먼) 텍스처의 큰 레벨을
빼고(잉여가 없으면 가장 큰 레벨), 아니면 결핍이 가장 큰 텍스처에 다음 레벨을 넣되 예산에 안 맞으면 대신 잉여를
빼고, 그것도 아니면 **한 레벨 여유**(경계에서 흔들리는 want가 매 프레임 재구성하지 않게)를 넘는 잉여만 뺀다.
카메라·화면 크기가 없거나 메시가 안 쓰는 텍스처(UI·파티클)는 1단계처럼 통째로. `project.toml [render]`에
`texture_streaming_budget_mb`(기본 512, Unity 기본값; 0=무제한)·`texture_mip_bias`(기본 0), 프로파일러
패널·`get_frame_stats`에 상주 바이트·예산·미달 개수. 통합 테스트는 33유닛 거리의 단위 구가 720p에서 39px라
**64 레벨에 머무는 것**(1단계 구현은 통째로 올려 실패)을, 가까이 오면 프레임당 한 레벨씩 통째로, 멀어지면
여유 아래까지 내려가고, 1바이트 예산은 카메라와 무관하게 1×1까지, 바이어스 2는 두 레벨 아래에 멈추는 것을 잰다.

**텍스처 스트리밍 — 텍셀 밀도(2026-09-27).** 2단계는 "텍스처가 오브젝트에 한 번 깔린다"고 가정했다. Unity는 렌더러의 UV
밀도, Unreal은 메시 빌드 때의 `TexelFactor`로 그 가정을 측정값으로 바꾼다. 구현: `GpuMeshRegistry`가 등록 때 UV 범위의
너비·높이 중 큰 쪽(`compute_uv_extent`: 한 번 깔리면 1, 네 번 타일이면 4, 아틀라스 1/4이면 0.25; 정점이 없거나 UV가 전부
같으면 1)을 기억하고, `stream_textures`가 투영 픽셀을 그 값으로 나눈다 — 네 번 타일된 텍스처는 반복마다 1/4 크기로 보여
두 레벨 덜 원하고, 아틀라스 1/4은 네 배 크게 보여 두 레벨 더 원한다. 통합 테스트는 같은 팔면체(단위 구와 같은 바운딩)를
같은 33유닛에 두고 UV만 1/4/0.25로 바꿔 want가 2/4/0이 되는 것을 잰다 — 밀도를 무시하면 셋 다 2.

**텍스처 원본 픽셀 해제 — `release_pixels`(2026-09-28).** 스트리밍 3단계 뒤에도 `Assets<TextureAsset>`이 디코드된 픽셀을
텍스처마다 이미지 한 장만큼 RAM에 들고 있었다(핫리로드 핸들이 붙듦). Unity는 "Read/Write Enabled"가 꺼져 있으면(기본) 업로드
뒤 CPU 사본을 버린다. 여기서는 **사이드카 옵트인**(`release_pixels`, 기본 off)으로 했다: 재질·UI 이미지의 업로드(`TextureCache`)가
끝나면 픽셀을 비우고 `pixels_released`를 세우며, 크기·설정·핸들은 남겨 파일이 바뀌면 새 픽셀로 한 번 더 올리고 다시 비운다.
기본이 off인 이유: 스카이박스와 터레인 레이어는 재질 경로의 GPU 사본을 쓰지 않고 **픽셀을 직접 읽어 따로 올리므로**, 같은
이미지를 재질과 함께 쓰면 그 둘이 빈 버퍼를 만난다 — 그 경우 조용히 아무것도 안 올리는(wgpu 검증 패닉) 대신 한 번 경고하고
건너뛴다(스카이박스는 경로를 기록해 재시도를 멈추고, 터레인은 실패한 로드처럼 `PendingTerrain`을 거둔다). 해제 자체가
`Modified` 이벤트를 내므로 재업로드 시스템은 `pixels_released`인 에셋을 건너뛴다(빈 버퍼 업로드 방지). 근본 해법은 스카이박스·
터레인도 `TextureCache`의 GPU 사본을 공유하는 것 — 그때 기본값을 Unity처럼 뒤집을 수 있다.

**GPU 스키닝(2026-09-24, #1883 측정 → #1884 구현).** 격리 측정(릴리스, `skinning_cost_table`)에서
CPU 스키닝은 애니메이션 캐릭터당 프레임 0.04~0.05ms — **100마리 4.2ms, 300마리 15.4ms**, 그중
~90%가 정점 블렌드+업로드였다(옛 "100마리 2.8ms"는 전체 씬 델타). Unity GPU(Batched)·Unreal
GPU Skin Cache·Godot 4 스켈레톤 패스가 수렴하는 대로 **컴퓨트 패스가 메시의 정점 버퍼에 직접
써서** 메인·CSM·포인트 섀도우 파이프라인은 무변경, 조인트 합성만 CPU에 남겼다. ⚠️ 첫 버전은
이미터당 `queue.submit`이라 마리당 0.028ms로 35%밖에 못 줄였고, 프레임당 submit 하나로 묶자
**마리당 0.008ms — 100마리 0.81ms, 300마리 2.6ms**(83% 감소)가 됐다. 비용은 블렌드가 아니라
제출이었다.

---

**작성일:** 2026-07-31 (원본) → 2026-08-26 전면 갱신 → 2026-09-09 재검수 → **2026-09-11 재검수**

> **2026-09-11 재검수 요약.** 2026-09-09판이 남은 격차로 지목한 두 축이 모두 움직였고,
> 그 판의 **수치 근거 하나가 틀렸던 것으로 밝혀졌다.**
>
> * **오디오 — 격차 해소.** 856줄에서 **3,141줄**이 됐다(3.7배). 믹서 버스(#1837), DSP
>   이펙트 체인(#1838), 오클루전(#1839), 런타임 파라미터(#1840). 2026-09-09판이 "없음"으로
>   적은 세 가지가 전부 있고, 세 레퍼런스 엔진이 모두 갖고 있으나 이 문서가 요구하지도
>   않았던 **런타임 파라미터 제어**까지 있다.
> * **UI — 해상도 독립성 확보.** `ui_state.rs` 254 → **551줄**. 정규화 앵커(#1841)로
>   Unity/Unreal/Godot과 같은 배치 모델이 됐다. 레이아웃 컨테이너는 여전히 없다.
> * **규모 — 개선됐으나, ⚠️ 아래 판의 수치가 디버그 빌드였다.** 섀도우 패스 인스턴싱(#1836)으로
>   draw가 8,481 → 2,116으로 줄었다. 그러나 **2026-09-09판의 모든 프레임 시간은 `cargo test`
>   (dev 프로필) 값이었다.** 릴리스로 재보니 같은 씬이 **2.87ms(≈350 FPS)**다. 상대적 개선은
>   유효하지만 "엔진이 CPU 바운드"라는 서술은 **무효**다. 자세한 것은 아래 1-c.
>
> **2026-09-09 재검수 요약.** 2026-08-26판이 "의도적으로 보류 중인 큰 백로그"로 적었던
> **15개 항목이 전부 출하됐다**(로드맵 item 43~57). 번호 항목 1~57이 모두 완료됐고, 남은
> 미체크 박스는 item 55의 '단일 실행 파일' 하나뿐이며 의도적으로 범위 밖이다. 각 항목은
> 로드맵 산문이 아니라 **소스 경로 존재 확인**으로 검증했다.
>
> 그 결과 **판정표의 거의 모든 행이 바뀌었고**, 축 두 개가 새로 식별됐다 — **규모**(손으로
> 저작된 최대 씬 24 엔티티)와 **UI 프레임워크**(254줄). 그리고 **오디오는 856줄 그대로**로,
> 다른 모든 축이 전진하는 동안 유일하게 손대지 않은 축이 됐다. 자세한 것은 맨 아래
> "남은 진짜 격차".
>
> ⚠️ 아래 본문의 크레이트 라인 수 표는 **2026-08-26 시점 값**이다. 2026-09-09 실측으로
> `bsengine-physics` 1,688→5,553, `bsengine-network` 467→1,689, `bsengine-asset`
> 9,583→11,564, `bsengine-render` 2,319→3,478로 늘었다.
>
> 2026-09-11 실측: **`bsengine-audio` 856→3,141**, `bsengine-core` →7,242,
> `bsengine-scripting` →18,118, `bsengine-rhi-wgpu` →29,019.
> 컴포넌트/op 카탈로그는 **72 / 278**(2026-09-09 71 / 273).
**근거:** 각 크레이트 소스 코드 직접 조사(라인 수, 실제 구현 내용), `ENGINE_ROADMAP.md`(1~42번
항목 전체), 이후 추가로 병합된 PR들(엔티티 계층, 프리팹 시스템 전체, 픽셀/스크린샷 검증,
에디터 UI 리디자인, CI 성능 개선).

이 문서는 `docs/superpowers/specs/2026-07-28-bsengine-vs-unity-unreal-comparison-design.md`에서
계획된 산출물이다. 2026-07-31 최초 작성 이후 약 4주간 로드맵 item 23~42가 전부 완료됐고,
로드맵에 없던 대형 작업(엔티티 계층/씬 부모-자식 관계, 프리팹 시스템 전체 — 생성/중첩/순환
탐지/필드별 override tracking/pull-sync, 헤드리스 픽셀·스크린샷 검증, 에디터 UI 리디자인
phase 3+4, CI E2E 리플레이 33배 가속)까지 병합되면서 원본의 "매우 큼"/"큼" 판정 다수가
무효화됐다. 이번 갱신은 **판정을 다시 매기는 것**이지, 사소한 오타 수정이 아니다.

---

## 방법론

문서/스펙을 읽고 추측하는 대신, 각 축마다 다음 근거를 직접 확인했다:
- 관련 크레이트의 소스 코드(파일 목록 + 라인 수 + 실제 구현 내용)를 직접 grep/read
- `ENGINE_ROADMAP.md`에 기록된 각 기능의 완료 조건과 구현 방식 설명
- 새 기능이 실제로 존재하는지 파일 경로/함수 시그니처 수준에서 확인(예: `prefab.rs`의
  `instantiate_prefab`, `validate_prefab_descriptor` 실존 확인)

각 크레이트의 소스 라인 수(공백 포함, `crates/*/src/**/*.rs` 합계, 2026-08-26 기준):

| 크레이트 | 라인 수 | 2026-07-31 대비 | 비고 |
|---|---:|---:|---|
| bsengine-editor | 100,084 | +7,414 | MCP 툴 다수, 프리팹/기즈모 UI 추가 |
| bsengine-asset | 9,583 | **+9,365** | "경로→바이트 캐시"에서 실제 에셋 파이프라인으로 |
| bsengine-scripting | 16,440 | +1,953 | |
| bsengine-rhi-wgpu | 12,477 | +1,563 | 렌더 백엔드 + 에디터 패널 |
| bsengine-scene | 3,819 | **+2,925** | 프리팹 시스템 전체 |
| bsengine-gltf | 3,108 | +1,897 | 스켈레탈 스키닝 등 |
| bsengine-core | 5,878 | +800 | |
| bsengine-render | 2,319 | +1,718 | 파티클 등 |
| bsengine-runtime | 2,606 | +1,212 | |
| bsengine-mcp | 2,359 | +477 | |
| bsengine-physics | 1,688 | +451 | 캐릭터 컨트롤러 |
| bsengine-app | 2,124 | -530 | |
| bsengine-audio | 856 | +605 | 3D 포지셔널 오디오 |
| bsengine-catalog | 1,200 | (신규) | 컴포넌트/op 카탈로그 |
| bsengine-input | 893 | 0 | |
| bsengine-network | 467 | 0 | |
| bsengine-window | 383 | 0 | |
| bsengine-plugin | 290 | 0 | |
| bsengine-ecs | 62 | (신규) | bevy_ecs 얇은 래퍼 |
| bsengine-demo | 79 | (신규) | 예제 바이너리 |

(`bsengine-rhi`는 2026-08-26 삭제됨 — 채택된 적 없는 죽은 RHI 트레이트 추상화였음, PR #1799.)

전체 워크스페이스 약 **166,700줄**(2026-07-31 대비 +31,000줄, +23%). 가장 극적인 변화는
**에셋 파이프라인**(218줄 → 9,583줄, 44배) — 원본 문서가 "가장 원시적인 구현"이라 판정한
축이 이제 가장 크게 성장한 축이다.

---

## 축별 비교

### 1. 렌더링/그래픽스

**Unity/Unreal:** GI(라이트매스/Lumen), 스크린스페이스+리얼타임 리플렉션, IBL, 다양한
안티에일리어싱(TAA/FXAA/DLSS), 볼류메트릭 포그, 파티클 시스템, 터레인 시스템, LOD,
오클루전 컬링, 노드 기반 머티리얼/셰이더 그래프 에디터.

**BSEngine 현재:**
- wgpu 기반(Vulkan/Metal/DX12 이식 가능), Cook-Torrance PBR
- 방향광 PCF 섀도우, 포인트라이트 섀도우(선형거리 큐브 배열)
- Bloom, ACES 톤매핑, SSAO
- **파티클 시스템**(item 28) — `bsengine_core::ParticleEmitter`, burst/rate 방출, 수명
  관리, 전용 렌더 패스(`particles.rs`). 헤드리스 테스트에서도 실제 방출 검증됨.
- 프러스텀 컬링(바운딩 스피어)
- CPU 스켈레탈 스키닝 — glTF skin/joint 파싱, 매 프레임 CPU LBS 블렌딩.
  ⚠️ **2026-09-09 정정:** 이 줄은 원래 "의도적으로 캐릭터 1~2개 규모용"이라고 적혀 있었고,
  첫 작성 이래 한 번도 측정되지 않은 추정이었다. 실측하니 **애니메이션이 도는 여우 100마리가
  2.8ms**(마리당 0.03ms)였다 — 1~2개가 아니라 수십~수백 규모다. 아래 "1-b. 페이즈 2" 참조.
  GPU 스키닝이 없다는 사실은 그대로지만, 그것이 캐릭터 수를 한 자릿수로 묶는다는 함의는
  사실이 아니었다.
- 커스텀 WGSL 셰이더 + 셰이더 자체 time 유니폼
- **CI 헤드리스 렌더 fast-path**(2026-08-26) — 그림자/SSAO/블룸을 clear-only로 건너뛰는
  모드가 CI 리플레이에만 적용됨. 실제 게임 렌더 품질에는 영향 없음(엔지니어링 인프라 개선).

**2026-09-09 추가 (item 43~50) — 위 "여전히 없음"이 전부 뒤집혔다:**
- **프레임 프로파일러**(43) — 텍스처 메모리 추적, 드로우콜/삼각형 카운터, GPU 패스 타이밍
- **터레인**(44) — 청크 메시 + 하이트필드 콜라이더, 4레이어 스플랫, 에디터 브러시 툴
- **LOD**(45) — 히스테리시스 상태 머신. 터레인 청크도 같은 메커니즘 재사용
- **오클루전 컬링**(46) — CPU 소프트웨어 래스터화. 드로우콜 71→11 실측
- **안티에일리어싱**(47) — TAA(Halton 지터 + 히스토리 재투영)
- **GI/IBL**(48) — 큐브맵 IBL + BRDF LUT, 라이트 프로브 볼륨(L2 SH)
- **볼류메트릭 포그**(49) — froxel 컴퓨트 패스 + 섀도우 샘플링 라이트 샤프트
- **셰이더 그래프**(50) — 그래프→WGSL 컴파일러 + 노드 에디터 패널. WGSL 텍스트 경로는
  1급으로 유지(테스트로 고정)

**여전히 없음(2026-09-17 갱신):** ~~GPU 스키닝(CPU LBS만)~~(#1884 컴퓨트 스키닝, 맨 위 절 참조),
데칼. (캐스케이드 섀도우 맵은 #1843으로 해소.)

**⚠️ 2026-09-11 정정 — CSM을 "품질 티어"로 분류한 것이 틀렸다.**
이 문서는 CSM을 계속 "콘텐츠가 요구하기 전엔 시작할 근거가 없는 항목"으로 묶어왔다.
실제로 코드를 열어보니 `compute_light_view_proj`가 `Vec3::ZERO`를 무조건 바라보며
**60×60 박스를 월드 원점에 고정**하고 있었다. `games/scale-level`은 x = 0..152에 저작돼
있으므로 **출하된 데모의 대부분이 어떤 해상도에서도 방향광 그림자를 받지 못했다.**
이건 품질 등급이 아니라 **지목 가능한 결함**이었고, 콘텐츠는 이미 요구하고 있었다.
#1842로 카메라 추종(Unity의 "stable fit" — 바운딩 스피어)으로 교체했다.

→ **CSM은 #1843으로 출하됐다.** 캐스케이드 4개, `[render]`에서 저작 가능
(`shadow_distance` / `shadow_cascades` / `shadow_cascade_blend`), 경계 크로스페이드 포함.

분할은 **Unreal의 `CascadeDistributionExponent`** 방식(`거리 * (i/n)^지수`)을 택했다 —
Unity·Godot의 손으로 적는 퍼센트 표는 캐스케이드 개수마다 표가 따로 필요한데 지수식은
임의의 n에 일반화된다. 기본 지수 2.0이 Unity의 4캐스케이드 기본값과 몇 포인트 안에서
일치하며, **주석으로 주장하지 않고 테스트로 단언**했다.

**메모리 총량은 의도적으로 불변**: 캐스케이드당 1024²이므로 4장이 예전 단일 2048² 한 장과
정확히 같다. Unity의 섀도우 아틀라스와 Godot의 `directional_shadow_size`가 모두 고정
총량을 캐스케이드로 나누는 방식이고, Unreal만 캐스케이드마다 풀 해상도를 잡는다. 2:1로
갈리는 지점에서 다수를 따랐고, **컴파일 타임 단언**으로 고정했다 — 기본 VRAM 예산이 4배가
되는 변경은 테스트도 경고도 내지 않고 그냥 모든 플레이어에게 4배를 물리기 때문.

경계 페이드는 **기본 on**(Unreal 선례). Unity와 Godot은 기본 off이고
`shadow_cascade_blend = 0`이 그 동작을 정확히 재현한다.

⚠️ **로드맵/비교 문서의 산문을 근거로 항목을 분류하지 말 것.** "CSM 없음"이라는 옛 표현을
그대로 옮겨 적었을 뿐인데, 코드가 실제로 무엇을 하는지 확인하자 분류가 뒤집혔다.

**판정:** **격차 큼 → 작음.** 원본이 "콘텐츠를 채우는 도구가 전무"라 지적한 상태는 해소됐다.
~~남은 것(CSM/GPU 스키닝)은 기능 부족이라기보다 **규모 격차의 렌더링 쪽 얼굴**이다.~~ 둘 다
해소됐다(CSM #1843, GPU 스키닝 #1884).

---

### 2. 게임플레이 시스템 깊이

**물리 (`bsengine-physics`, 1,688줄)**
- 있음: rigidbody, collider, raycast, sensor 트리거, MCP 툴 부착/해제
- **캐릭터 컨트롤러**(item 27, 신규) — 원본 문서가 "없음"으로 판정했던 항목. 넉백도 이제
  스크립트가 위치를 흉내내는 방식이 아니라 **실제 Rapier 임펄스**로 동작(원본 문서가
  "실증된 한계"로 지적했던 Kinematic-바디-무시-임펄스 문제가 해결됨).
- **조인트/제약**(item 51) — Fixed/Revolute/Spherical, 씬에서 이름으로 저작
- **래그돌**(item 52) — 본별 캡슐 바디 + 조인트, ASM 상태에서 전환/복귀 블렌딩
- **비히클 물리**(item 53) — Rapier `DynamicRayCastVehicleController`, 휠 레이캐스트+서스펜션,
  보이는 휠 엔티티. `bsengine-physics` 1,688→5,553줄
- 여전히 없음: 소프트바디/천

**애니메이션**
- 있음: `AnimationStateMachine` + 크로스페이드, **1D 블렌드 스페이스**(item 29, 신규 —
  원본 문서가 "블렌드 트리 없음"으로 지적했던 항목이 부분적으로 해소됨: 속도 같은 단일
  연속 파라미터로 블렌드 가능. 다차원 블렌드 트리는 아직 없음)
- **two-bone IK + 리타게팅**(item 54) — `bsengine-gltf/src/ik.rs`
- 여전히 없음: 다차원 블렌드 트리(1D만), 풀바디 IK

**내비게이션**
- **실제 폴리곤 navmesh**(item 26, 신규) — 원본 문서가 "이름과 실제 구현의 괴리"로 강하게
  지적했던 균일 그리드 A*가 실제 레벨 지오메트리 기반 navmesh로 교체됨. "NavMesh"라는
  이름과 구현이 이제 일치한다.

**오디오 (`bsengine-audio`, 2026-09-11 기준 3,141줄)**
- **3D 포지셔널 오디오**(item 25) — 원본 문서가 "매우 큼" 격차로 지적했던 항목.
  엔티티 위치 기반 거리 감쇠 구현됨.
- **믹서 버스·DSP 이펙트·오클루전·런타임 파라미터** — 2026-09-11에 전부 추가됨
  (#1837~#1840). 아래 "남은 진짜 격차 → 2. 오디오" 참조.
- 여전히 없음: 에디터 믹서 패널, send/return 버스, 스냅샷/더킹

**네트워킹 (`bsengine-network`, 467→1,689줄)**
- 있음: 서버/클라 역할 구분, Transform 동기화
- **클라이언트 예측 + 서버 재조정**(item 56) — `MSG_CLIENT_INPUT`(시퀀스 번호), 서버의 마지막
  처리 시퀀스 에코, 미확인 입력 재생
- **스냅샷 보간**(item 56) — `interpolation_delay_ticks`만큼 과거를 렌더. 최신 스냅샷을 지나면
  외삽하지 않고 **정지**한다(네트워크 문제가 네트워크 문제처럼 보이도록)
- **관심 영역(AOI)**(item 56) — `aoi_radius`. 업데이트를 끊을 뿐 엔티티를 숨기지는 않는다
- ~~여전히 없음: RPC 프레임워크~~ **#1854/#1855로 해소.** 신뢰성 채널(시퀀스+32비트 ack 비트필드
  +재전송+재정렬 버퍼) 위에 Unreal의 `Server`/`Owner`/`NetMulticast` 라우팅. 소유권은 서버가 검사

**판정 (2026-09-09):** 물리는 item 51~53으로 **작음**(소프트바디/천만 남음), 애니메이션은
item 54로 **작음**(다차원 블렌드 트리·풀바디 IK 남음), 네트워킹은 item 56으로 **중간→작음**
(RPC만 남음).

**추가 (2026-09-21):** 씬 스트리밍이 #1866(추가 로드/언로드 + 스크립트 API)과
#1867(거리 기반 자동 스트리밍)로 들어왔다. 거리 기반은 **세 엔진 중 Unreal만** 갖고 있던 것이다
(Unity는 추가 로딩만 주고 트리거는 스크립트에 맡기며, Godot은 둘 다 없다).

⚠️ **여기서 내 수치 보고가 틀렸다.** "스트리밍 히치 16.2ms"라고 적었던 건 로드 *전*
프레임(1,231 엔티티)과 로드 프레임(2,462)을 비교한 값이다. 로드 *후* 정상 상태와 비교하면
**-1.59ms** — 로드 프레임이 오히려 빠르다. 비용은 일회성이 아니라 "씬이 두 배가 됐다"는
영구 비용이었고, 그 오독 위에 세운 설계 둘(비동기 로딩, 스폰 분할)이 무효가 됐다.
⚠️ 히치를 다시 잴 때는 **로드 *후* 프레임과 비교할 것.** 로드 *전*과 비교해 "히치 16.2ms"로 오독한 적이 있고, 그 위에 설계 두 개(비동기 로딩·스폰 분할)를 세웠다가 전부 무효가 됐다. 올바르게 재면 -1.59ms로, 히치가 없다.

실제 일회성 비용은 1,231 엔티티에 약 5.9ms(엔티티당 4.8µs), 릴리스 기준.

**정정 (2026-09-19):** 천이 #1861~#1864로 네 조각 전부 닫혔다(시트+고정 정점 → 씬 충돌 →
굽힘 강성 → 라이브 재생성). 위 2026-09-09 판정의 "소프트바디/천만 남음"이 소진됐으므로
**물리 축에 남은 명명된 격차는 없다.** 자기 충돌까지 #1865로 닫혀, 천은 Unity/Unreal이
가진 항목을 전부 갖췄다(강성·굽힘·감쇠·반복·중력·고정점·씬 충돌·자기 충돌). Godot은
굽힘과 자기 충돌이 없으므로 이 축에서는 우리가 더 많다.

⚠️ **#1862가 #1861의 실제 버그를 찾았다** — 천의 세계 변환을 `Transform`에서 읽고 있었는데,
케이프는 캐릭터에 부모로 붙으므로 그건 어깨로부터의 오프셋일 뿐이다. 충돌이 붙기 전에는
로컬/세계 구분이 관측 불가능해서 드러나지 않았다. **다음 기능이 이전 기능의 결함을 드러내는
경우**이므로, 축을 한 조각씩 닫을 때 앞 조각을 다시 의심할 것.

**정정 (2026-09-18):** 위 판정의 세 항목이 전부 닫혔다. 물리는 천(#1861)으로,
애니메이션은 풀바디 IK(#1860)로, 네트워킹은 RPC(#1854/#1855)로. 렌더링에서도 SSR(#1859)과
데칼(#1856~#1858)이 닫혔다. 판정을 지우지 않고 남겨 두는 이유는 위의 2026-09-11 정정과 같다 --
그 판정이 실제로 다음 작업을 결정한 근거였기 때문이다.

⚠️ 남은 것을 이 문서의 산문에서 고르기 전에 grep으로 확인할 것. 이 문서는 이미 세 번 낡았고,
그때마다 "미착수"라고 적힌 항목이 이미 구현돼 있었다.

**정정 (2026-09-11):** 위 판정은 "오디오만 856줄 그대로이며 가장 뒤처진 축"이라고 적었다.
그 뒤 #1837~#1840으로 3,141줄이 되면서 그 서술은 더 이상 성립하지 않는다. 남겨 두는
이유는 그 판정이 실제로 다음 작업을 결정한 근거였기 때문이다.

---

### 3. 콘텐츠 파이프라인 (에셋)

**Unity/Unreal:** GUID 기반 에셋 데이터베이스, 임포트 세팅, 파일 변경 감지 핫리로드,
의존성 그래프, 에셋 번들/쿠킹.

**BSEngine 현재 (`bsengine-asset`, 9,583줄 — 원본 대비 44배 성장):**
- **`bevy_asset` 통합**(item 23) — 원시 경로→바이트 캐시에서 실제 에셋 서버로
- **파일 변경 감지 핫리로드 워처**(item 24)
- **안정적 GUID 에셋 identity**(item 30) — `.meta` 사이드카 기반, 파일 이동/이름변경에도
  참조가 안 깨짐(스캔 기반 identity 검증 테스트로 확인됨)

- **쿠킹/패키징**(item 55, 2026-09-09) — 진입 씬에서 도달 가능한 에셋만 수집하는 도달성
  워크. `loose`(파일 그대로)와 `pak`(자체 포맷 무압축 아카이브) 두 모드. 미해결 참조는
  빌드를 실패시키고 그걸 이름 지은 파일과 함께 보고한다.
- **임포트 세팅**(2026-09-23, #1878 텍스처 · #1879 모델) — `.meta` 사이드카의 `import:`
  필드, Unity `.meta`/Godot `.import`와 같은 자리. 텍스처는 sRGB·밉맵·필터·랩(기본값은
  세 엔진 공통: sRGB 켬·밉맵 켬·Linear·Repeat), 모델은 균일 스케일과 애니메이션 임포트
  여부(기본 1.0·켬). 스케일은 Unity/Unreal/Godot(`apply_root_scale`)처럼 **베이크** —
  정점·노드 이동·역바인드 행렬 이동열·이동 키 네 곳 — 하며, 스킨 캐릭터가 정확히 s배
  포즈로 변형되는지를 실제 스키닝 경로로 검증한다. `.meta` 편집은 옆 에셋을 핫리로드한다.
  MCP `asset_import_settings`(#1880)로 에이전트가 읽고 고칠 수 있다 — 부분 편집은 기록된
  값 위에 병합되고, 모르는 필드는 무시가 아니라 오류이며, 기존 identity(guid)는 보존된다.

**여전히 없음:** ~~임포트 세팅~~(→ 위 항목. 텍스처 압축/포맷 변환은 여전히 없음), ~~의존성
그래프 시각화~~(#1886/#1887), ~~**단일 실행 파일**~~
(2026-09-28 `--mode single`, 맨 위 절 참조 — 아카이브를 exe 꼬리에 임베드, macOS는 옆에).

**판정:** 원본의 "가장 원시적인 구현" 판정은 무효화된 지 오래고, item 55로 마지막 구멍인
쿠킹/패키징까지 메워졌다. **격차 매우 큼 → 작음.**

---

### 4. 에디터 워크플로우/UX

**Unity/Unreal:** 프리팹 시스템, 타임라인/시퀀서, 터레인/파티클 에디터, 비주얼
스크립팅(Blueprint), 프레임 프로파일러/GPU 디버거, 빌드/패키징 파이프라인.

**BSEngine 현재:**
- egui_dock 기반 도킹 패널: Hierarchy / Inspector / Viewport / Asset Browser
- `bevy_reflect` 기반 범용 컴포넌트 편집 — 타입별 하드코딩 없이 임의 컴포넌트 필드 편집
- **트랜스폼 기즈모 이동+회전+스케일**(Scale gizmo 신규, 2026-08-25) — 원본 문서가
  "명시적 보류"로 적었던 항목이 해소됨. 축별 드래그는 가산, 균일 핸들 드래그는 승산(비균일
  축 비율 보존).
- **프리팹 시스템 전체**(신규, 원본 문서가 "없음"으로 명시했던 항목) —
  - 씬/스크립트/에디터 3개 경로에서 프리팹 인스턴스화, 중첩 프리팹, 순환 참조 탐지
  - **필드별 override tracking** — 물리/라이트/카메라/에셋 참조 필드별로 개별 구현,
    인스턴스가 프리팹 소스와 다르게 수정된 필드를 추적
  - **Pull-sync** — 프리팹 소스를 다시 저장하면 override 안 된 필드는 모든 인스턴스에
    전파됨(신규 필드 추가 시 기존 인스턴스로 리싱크되는 케이스까지 커버)
  - 에디터 Hierarchy 패널의 "Apply to Prefab" 버튼으로 인스턴스 변경을 소스에 역전파 가능
- Undo/Redo, 멀티셀렉트, 키보드 단축키
- **AI 에이전트 전용 조작 경로:** MCP 툴 다수 + `set_reflected_component` 범용 리플렉트
  부착 툴 — Unity/Unreal에 대응 개념 자체가 없음
- **헤드리스 픽셀/스크린샷 검증**(신규) — `get_pixel`/`screenshot` MCP 툴로 AI 에이전트가
  실제 렌더링된 프레임을 이미지로 받아볼 수 있음(MCP 이미지 콘텐츠 블록). 렌더링/머티리얼/
  파티클처럼 트랜스폼만으로는 검증 불가능했던 영역까지 AI가 직접 확인 가능해짐.

**2026-09-09 추가 — 패널이 4개에서 7개로:**
- **프로파일러 패널**(item 43) — 프레임 타이밍, 패스별 GPU 비용, 드로우콜/삼각형/텍스처 메모리
- **셰이더 그래프 패널**(item 50) — 노드 에디터. `.shadergraph.ron`을 직접 열고 저장
- **타임라인 패널**(item 57) — 트랙 뷰, 스크러빙, 컷신 미리보기, 키프레임 편집/저장
- **터레인 브러시 툴**(item 44) — 뷰포트에서 높이 조각 + 텍스처 페인팅
- 메시 3D 썸네일/에셋 디스크 캐시/에셋 브라우저 워처도 완료(post-release 감사 항목)

**2026-09-23 추가 — 파티클 패널(#1882):** 씬의 모든 이미터를 살아있는 파티클 수와 함께
나열하고, 이미터별 Burst/Restart와 프리뷰 재생/일시정지/속도(0.1~4x)/Restart All을 제공한다.
Unity의 Scene 뷰 Particle Effect 오버레이·Niagara 프리뷰 툴바·Godot의 에디터 시 방출이
수렴하는 네 가지(재생/일시정지, 재생 속도, 재시작, 살아있는 수)가 그대로다. 파라미터는
전처럼 반사 인스펙터에서 편집(행 클릭 = 엔티티 선택). 프리뷰 제어는 **에디터 모드 + 정지
상태에서만** 적용되어 실행 중인 게임의 이펙트 속도에 새지 않는다.

**여전히 없음:** 비주얼 스크립팅(Blueprint 대응물). ~~파티클 전용 에디터 UI~~(위 #1882).

**판정 (2026-09-09):** 원본이 "없음"이라 적었던 항목이 전부 해소됐다 — Scale gizmo, 프리팹
시스템, 타임라인/시퀀서, 프로파일러, 터레인 에디터, 패키징. **격차 큼 → 작음.** 남은 것은
비주얼 스크립팅 하나인데, 이건 AI-native 방향과 정면으로 어긋나는 항목이라 "격차"로 셀지
자체가 판단 대상이다(셰이더 그래프는 같은 이유로 텍스트 경로를 1급으로 유지한 채 넣었다).

---

### 5. 스크립팅/프로그래밍 API

**Unity:** C# — 정적 타입, 전체 .NET 생태계, IDE 디버거 완전 지원.
**Unreal:** C++ (엔진 소스 접근) + Blueprint 비주얼 스크립팅.

**BSEngine 현재:** Deno Core(V8) 기반 JavaScript, `bsengine-scripting` 16,440줄. 동적
타입이라 정적 타입 체크가 없고, 비주얼 스크립팅도 없다 — 이 축은 JS라는 언어 선택 자체에서
오는 근본적 특성이라 원본 문서 이후 구조적으로 변한 것이 없다.

> ⚠️ **위 문단은 오진이다.** 아래 「정정 — "스크립팅 타입 안전성 = JS 근본 특성"은
> 오진이었다」를 볼 것. 언어 탓이 아니라 엔진이 자기 API의 타입을 배포하지 않던 것이었고,
> #1848이 `scripts/api.d.ts`를 전체 표면으로 생성해 해소했다. 비주얼 스크립팅이 없다는
> 부분만 여전히 맞다. **이 포인터가 없어서 같은 문단을 근거로 두 번 잘못 분류했다.**

**판정:** 원본 문서와 동일. **Unity C# 대비 격차 있음.** 다만 텍스트 코드라 AI 에이전트가
직접 읽고 쓰기엔 유리한 형태라는 판단도 유지.

---

### 6. BSEngine만의 강점 — Unity/Unreal에 없는 축

**AI-Native 에디터 조작:** MCP 툴로 AI 에이전트가 에디터를 완전히 조작 가능. 프리팹
생성/적용까지 MCP 경로로 가능해져 이 축이 원본 문서 이후 더 넓어졌다.

**헤드리스 E2E 테스트 + 리플레이:** `bsengine-runtime --test`의 프로토콜로 실제 게임
플레이스루를 기록·재생 검증. 원본 문서 작성 이후 여기에 **픽셀/스크린샷 검증**이
추가되어, 트랜스폼/상태값만으로는 잡을 수 없던 렌더링/머티리얼 버그까지 AI가 직접
"보고" 검증할 수 있게 됐다 — Unity/Unreal에도 준하는 것이 없는 검증 방식이 한 단계 더
깊어짐.

**엔지니어링 인프라의 자기 개선 사례:** CI의 E2E 리플레이 스텝이 소프트웨어 렌더링 환경에서
불필요하게 전체 렌더 파이프라인을 돌리고 있던 것을 발견해 33배 가속(2h50m → 5분).
Unity/Unreal 비교와는 직접 관련 없지만, "AI가 스스로 엔진 개발 워크플로우의 병목을 찾아
고친다"는 점에서 이 강점 축의 연장선.

**판정:** 원본 문서의 판정 유지 — 이 축들은 "따라잡아야 할 격차"가 아니라 BSEngine이
Unity/Unreal과 다른 방향으로 앞서 있는 지점이며, 이번 갱신 기간 동안 오히려 더 벌어졌다.

---

## 종합 판정 표

| 축 | 2026-07-31 | 2026-08-26 | 2026-09-09 | 2026-09-11 | 변화 |
|---|---|---|---|---|---|
| 에셋 파이프라인 | 매우 큼 | 중간 | 작음 | 작음 | 변화 없음 |
| 오디오 | 매우 큼 | 작음 | 작음 (손대지 않음) | **작음 (해소)** | 856→3,141줄. 버스·이펙트·오클루전·런타임 파라미터 전부(#1837~#1840) |
| 내비게이션 | 큼 | 작음 | 작음 | 작음 | 변화 없음 |
| 렌더링(콘텐츠 도구) | 큼 | 큼 (완화) | 작음 | 작음 | 변화 없음 |
| 프리팹/대규모 콘텐츠 지원 | 큼 | 중간 | 중간 (미검증) | **작음** | `games/scale-level` 1,238 엔티티가 릴리스에서 2.87ms |
| 물리(캐릭터/래그돌/천) | 중간 | 작음 | 작음 | **작음 (축 해소)** | 천 #1861~#1865 — PBD 시트·고정 정점·씬 충돌·굽힘 강성·라이브 재생성·자기 충돌. Unity/Unreal이 가진 것을 전부 갖췄고 Godot보다 많다 |
| 애니메이션(블렌드) | 중간 | 중간 (완화) | 작음 | **작음 (해소)** | ~~다차원 블렌드 트리~~ #1850. ~~풀바디 IK~~ #1860 — 후진 패스에서 공유 관절 평균, 전진 패스가 유일한 길이 복원 |
| 스크립팅 타입 안전성 | 중간 | 중간 | 중간 | **작음 (⚠️ "JS 근본 특성"은 오진이었음)** | `scripts/api.d.ts`가 2개 함수 → 전체 표면 생성(#1848). 파라미터 596개 중 459개가 구체 타입 |
| 네트워킹(예측/보간) | (미평가) | 중간 | 작음 | **작음 (해소)** | ~~RPC 프레임워크~~ #1854/#1855. 축 전체가 닫힘 |
| 에디터 조작성 | 작음 | 작음 | 작음 | 작음 | 패널 8개. ~~오디오 믹서 패널은 없음~~ #1853으로 해소 |
| 렌더링(기본 PBR/섀도우) | 작음 | 작음 | 작음 | **작음 (결함 1건 + CSM 해소)** | 절두체 원점 고정 버그 수정(#1842) + 캐스케이드 섀도우 맵(#1843). ~~SSR~~ #1859. ~~GPU 스키닝만 없고~~ #1884 컴퓨트 스키닝 — 격리 측정 릴리스 100마리 4.2ms → 0.81ms(맨 위 절) |
| **규모(씬 크기/스트리밍)** | (미평가) | (미평가) | 중간 (실측·개선됨) | **작음 (스트리밍 해소)** | 인스턴싱(#1836). ~~스트리밍 없음~~ #1866 추가 로드/언로드 + #1867 거리 기반 자동. ⚠️ **히치는 없었다** — 내가 보고한 16.2ms는 로드 *전* 프레임과 비교한 값 |
| **UI 프레임워크** | (미평가) | (미평가) | 중간 (신규 식별) | **작음** | 앵커(#1841) + 행/열(#1844) + Grid(#1846) + 이미지 실제 렌더링(#1845) + ~~스크롤~~(#1851/#1852, `{scroll: true}` 컨테이너 + 스크롤 op) |
| AI-native 조작/테스트 | 역격차(강점) | 역격차(강점) | 역격차(강점) | **역격차(강점)** | 변화 없음 — 여전히 대응 개념 없음 |

---

## ⚠️ 정정 — "스크립팅 타입 안전성 = JS 근본 특성"은 오진이었다 (2026-09-15)

이 표는 스크립팅 타입 안전성을 네 판 연속 **중간**으로 두고 이유를 "JS 근본 특성"이라고
적어왔다. **틀렸다.** 코드를 열어보니 `scripts/api.d.ts`는 **10줄에 함수 2개**(`log`,
`version`)였고, 네임스페이스 이름조차 실제 전역(`Bsengine`)과 달랐다. 실제 표면은 프렐류드
함수 약 300개 + op 282개다. **커버리지 1% 미만, 루트 이름도 틀림.**

즉 격차는 "JS에 타입이 없어서"가 아니라 **엔진이 자기 API의 1%도 설명하지 못하는 타입
정의를 배포하고 있어서**였다. 이건 언어의 성질이 아니라 고칠 수 있는 결함이다.

#1848로 생성 방식으로 바꿨다: 프렐류드를 평가해 살아있는 `Bsengine` 객체를 순회해 이름을
얻고, 각 래퍼가 전달하는 op의 **Rust 시그니처**에서 타입을 얻는다(#1847). 파라미터 596개 중
**459개가 구체 타입**, 나머지 137개는 추측 대신 `unknown`.

⚠️ **손으로 유지하던 것이 10줄로 썩은 원인이므로, 손으로 다시 쓰는 건 썩는 과정을 재시작할
뿐이다.** `catalog --check` 선례대로 드리프트를 테스트가 잡고, 그 테스트 자체를 뮤테이션으로
검증했다(생성 파일의 반환 타입 하나를 손으로 고치면 실패).

⚠️ **자신 있게 틀린 타입은 정직한 `unknown`보다 나쁘다** — 저자가 믿기 때문. 출력물을 눈으로
읽다가 두 건을 잡았다: (1) 반환값이 있는 op 282개 중 123개를 전부 `void`로 선언(TypeScript가
대입을 거부하므로 엔진이 지원하는 코드를 타입 정의가 거부하게 됨), (2) 파라미터를 **인덱스**로
op에 매칭 — `setContainer`는 인자 7개인데 op는 10개라 `opts`가 `columns: u32`를 받아
`number`가 됐고, `direction`은 실제로 `'horizontal'|'vertical'|'grid'` 문자열인데 `number`가
됐다. 지금은 **실제 전달 관계**를 따라간다(도달하는 인자 슬롯의 타입; 도달하지 않거나 변환되면
`unknown`).

⚠️ **비교 문서의 산문을 근거로 항목을 분류하지 말 것.** CSM에 이어 두 번째다
(1-c 절 참조). 둘 다 "코드를 열어 확인"이 분류를 뒤집었다.

## 남은 진짜 격차 (2026-09-11 기준)

**2026-08-26판이 "의도적으로 보류 중인 큰 백로그"로 적었던 15개 항목은 전부 출하됐다.**
GI/IBL, 안티에일리어싱, 볼류메트릭 포그, 터레인, LOD, 오클루전 컬링, 셰이더 그래프,
프레임 프로파일러, 빌드/패키징, 타임라인/시퀀서, 네트워킹 예측/보간/AOI, 애니메이션
IK/리타게팅, 래그돌, 조인트/제약, 비히클 물리 — `ENGINE_ROADMAP.md` item 43~57.
번호 항목 1~57이 모두 완료됐고, 미체크 박스는 item 55의 '단일 실행 파일' 하나뿐이며
그건 의도적으로 범위 밖에 둔 것이다.

이 갱신에서 각 항목은 로드맵 산문이 아니라 **실제 소스 경로 존재 확인**으로 검증했다.

### 1-c. ⚠️ 정정 — 아래 규모 수치는 전부 디버그 빌드였다 (2026-09-11)

**아래 1, 1-a, 1-b의 모든 프레임 시간은 `cargo test`(dev 프로필)로 잰 값이다.** wgpu의
검증 레이어는 최적화되지 않은 빌드에서 대단히 비싸다. 같은 씬·같은 draw 수·같은 삼각형
수로 `--release`에서 재측정한 결과:

| `games/scale-level`, 8 point + 8 spot | 디버그 | 릴리스 |
|---|---:|---:|
| 인스턴싱 전 (8,481 draws) | 40.64ms | **4.26ms** |
| 인스턴싱 후 (2,116 draws) | 19.80ms | **2.87ms** |

**유효한 것:** 상대적 개선. 인스턴싱은 릴리스에서도 1.48배다(#1836).

**무효인 것:** "엔진이 CPU 바운드"라는 서술. 출하 빌드는 1,238 엔티티 + 그림자를 드리우는
포인트 라이트 8개를 **약 2.9ms(≈350 FPS)**에 그린다. 예산 안쪽으로 한참 들어와 있다.
아래에 남은 µs/draw 수치들도 전부 디버그 값이다.

이 절을 지우지 않고 정정으로 남기는 이유는, 이 수치들이 #1833~#1836 네 개 PR의 근거였기
때문이다. 근거가 틀렸다는 사실 자체가 기록될 값어치가 있다.

⚠️ **성능 결론 전에는 `--release`로 잴 것, 그리고 어느 프로필인지 밝힐 것.** CI의 E2E
리플레이도 디버그로 도므로 그쪽 벽시계 시간 역시 출하 속도를 말해주지 않는다.

### 1. 규모 — 천장은 제거됐고, 이제 draw당 CPU 비용이 남았다

**2026-09-09 갱신 (#1834).** 아래 실측이 찾은 1024 천장은 제거됐고, 같은 측정이 프레임의
44%를 차지하던 호출 패턴도 드러내 함께 고쳤다. 셰이더 계약은 안 건드렸다.

|      N | draw_calls | cpu_ms (전) | cpu_ms (후) |
|-------:|-----------:|------------:|------------:|
|    500 |      1,005 |         7.4 |         5.0 |
|  2,000 |      4,005 |        21.6 |        14.2 |
|  5,000 |     10,005 |        70.3 |    **33.1** |

두 가지가 사실이었다:

- **`MAX_OBJECTS = 1024`는 하드웨어 한계가 아니라 임의의 상수였다.** 16 KiB 유니폼 바인딩
  제한은 draw마다 바인딩되는 *범위*(112바이트)에 걸리지 버퍼 전체에 걸리지 않고,
  `max_buffer_size`는 256 MiB다. 16384으로 올려도 검증 오류가 없다.
- **프레임의 97%가 CPU였고, 그중 44%가 호출 하나였다.** `write_buffer`를 오브젝트마다
  불렀고(호출당 6.2µs, 5,000개면 31ms), 패딩된 배열을 한 번에 쓰면 전부 회수된다. 벌크
  버전이 "쓰기를 아예 끈" 버전과 같은 값을 냈으므로 비용은 데이터 이동이 아니라 호출
  오버헤드였다.

**잘릴 때 경고가 붙었다**(프로세스당 1회). 침묵이 높이보다 나빴다는 게 애초 발견의 핵심이다.

⚠️ **단일 측정값은 15% 정도 편차가 있다.** 위 숫자는 유효숫자 두 자리로 읽을 것.

**남은 것:** 5,000개 33ms = 약 30 FPS. 여전히 draw call당 ~3.3µs의 CPU 비용이고, GPU는
2ms(6%)로 놀고 있다. 다음 후보는 **`set_bind_group` 제거(스토리지 버퍼)**와 **인스턴싱**인데,
전자의 실제 이득은 **아직 격리 측정되지 않았다** — 동적 오프셋을 상수로 고정했을 때 4ms가
절약됐지만 그때도 호출은 하고 있었다. 추정은 측정이 아니므로 후보로 남긴다.

---

### 1-b. 페이즈 2 — 저작된 레벨에서 재보니, 문서의 두 주장이 반대 방향으로 틀렸다

페이즈 1은 색칠한 프리미티브만 봤다. 페이즈 2는 `games/scale-level`(160×160 터레인,
프롭 1,200개, 애니메이션 도는 여우, 라이트, 캐릭터 컨트롤러, 스크립트)로 **전체 스택**을
잰다. 프롭 1,200개 고정, 한 번에 하나씩만 바꿔 실측:

| 구성 | cpu_ms | draws |
|---|---:|---:|
| 여우 0, 라이트 0 | 9.9 | 1,559 |
| **여우 100**, 라이트 0 | **12.7** | 1,759 |
| 여우 20, **포인트 1** | 26.7 | 6,333 |
| 여우 20, 포인트 2 + 스팟 4 | 45.0 | 11,067 |
| 여우 20, **포인트 8 + 스팟 8** | **165.5** | 39,471 |

**① "CPU 스키닝은 의도적으로 캐릭터 1~2개 규모용"은 틀렸다 — 심하게 보수적이었다.**
이 문장은 이 문서 첫 버전(2026-07-31)부터 축 1에 있었고 한 번도 측정되지 않았다.
**애니메이션이 도는 스킨드 여우 100마리가 2.8ms**, 마리당 0.03ms다. 몇 달간 엔진을 실제보다
훨씬 약하게 묘사해온 셈이다. (해당 문구는 위 축 1에서 수정했다.)

**② 아무도 주장하지 않은 라이트가 전부였다.** 섀도우 캐스팅 **포인트 라이트 하나가 ~18ms**,
draw call을 4,734개 추가한다 — 포인트 섀도우가 **6면 큐브 렌더**라 엔티티 1,231개가 draw
6,333개가 된다. `MAX_POINT_LIGHTS`(8)를 채우면 **165ms, 약 6 FPS**. 스팟은 큐브가 없어
포인트 옆에서 거의 공짜다.

**③ 처음으로 GPU가 실제로 일하는 지점을 찾았다.** 페이즈 1에서 GPU는 프레임의 3%로 놀았다.
8+8 구성에서는 `point_shadow` 패스만 **26.9ms**로 메인 패스(1.57ms)의 **17배**다. 규모의
병목은 오브젝트 수가 아니라 **그림자를 던지는 광원 수**다.

**다음 후보 (실측이 가리키는 것, 결정 아님):**
1. **포인트 섀도우의 광원 범위 컬링.** 포인트 라이트 하나가 6면 × 약 790개를 그린다 —
   `range: 45`인 광원이 160×160 월드의 대부분을 각 면에 그리고 있다는 뜻이다. 범위 밖 오브젝트를
   빼는 것이 규모 축에서 가장 값싼 다음 한 걸음으로 보인다.
2. 섀도우 캐스팅 광원 수 제한 또는 섀도우 아틀라스/캐싱.
3. 인스턴싱 — 페이즈 1이 남긴 draw당 CPU 비용.

⚠️ **이 표가 말하지 않는 것:** 메시는 여전히 `fox.glb` 하나뿐이고(저장소에 그것뿐), 프롭은
프리미티브다. 텍스처는 터레인 스플랫이 실제로 샘플링되지만 프롭별 텍스처는 없다. 단일 측정값
편차는 15% 정도다.

---

### 1-a. (기록) 천장을 찾은 최초 실측 — 1024에서 조용히 잘렸다

2026-09-09에 실제로 재봤다(`bsengine-runtime`의 `scale_sweep_table`, 이 머신, `fast_render`
off — CI의 clear-only 고속 경로를 켜면 그림자/SSAO/블룸이 안 돌아 측정 자체가 무의미해진다):

|      N | draw_calls | triangles | occluded |  cpu_ms |
|-------:|-----------:|----------:|---------:|--------:|
|    100 |        205 |    79,925 |        0 |   3.180 |
|    500 |      1,005 |   399,605 |        0 |   7.013 |
|  2,000 |      2,053 |   818,993 |        0 |  14.887 |
|  5,000 |      2,053 |   818,993 |        0 |  13.210 |

**2,000과 5,000이 바이트 단위로 같다.** 원인은 추론이 아니라 소스에서 확인했다 —
`MAX_OBJECTS`가 **1024**이고(`bsengine-rhi-wgpu/src/surface.rs:1163`, `MODEL_STRIDE` 256짜리
모델 유니폼 버퍼 1024칸), `render_frame`은 `.min(MAX_OBJECTS)`로 자르며 터레인 청크는
`break`한다. 2,053 = 2 × 1024 + 5 — 그려진 엔티티당 2패스(메인+섀도우) 더하기 상수.

**그리고 아무 경고도 없다.** 2,000개짜리 레벨을 저작한 사람은 천 개 남짓만 그려지는 것을 보고
어떤 진단도 받지 못한다. 격차의 크기보다 이 **침묵**이 더 나쁜 성질이다.

천장은 테스트로 박아뒀다(`entities_past_the_renderers_object_cap_are_silently_dropped`).
숫자가 아니라 **침묵을 단언**하므로, `MAX_OBJECTS`를 올리거나 경고를 추가하면 실패하면서 이
문서를 갱신하라고 알려준다.

> **그리고 실제로 그렇게 됐다(2026-09-21 대조).** #1834가 천장을 16384로 올리고 경고
> (`surface.rs`의 `warn_if_truncated`, 프로세스당 1회)를 추가하면서 그 테스트는 실패했고,
> 지금은 **반대를 단언**한다 — 엔티티 수가 잘리지 않고 draw 목록에 도달하는지(2,000 →
> 4,005 draw, 5,000 → 10,005). 위 문단은 그 시점의 기록으로 읽을 것.

**부수 관찰:**
- `occluded`가 모든 N에서 0. 오클루더는 저작 대상이고 이 그리드엔 없으니 정상이지만, 동시에
  **오클루전 컬링은 저작된 오클루더가 있을 때만 일한다**는 뜻이다. 규모를 자동으로 구해주지
  않는다.
- 1024 이하에서 cpu_ms는 N에 거의 선형이다(100→3.2ms, 500→7.0ms). **성능 병목이 오기 전에
  천장이 먼저 온다.**
- item 44~46(터레인/LOD/오클루전)은 전부 규모를 위한 기술이고 각각 정확히 검증됐지만, 그
  도구들이 필요해지는 크기에 닿기 전에 렌더러가 먼저 막는다.
- ~~**레벨 스트리밍이 없다** — 씬은 통째로 로드된다.~~ **#1866/#1867로 해소.** `loadSceneAdditive`/`unloadScene` + `StreamedScene` 앵커(경로·반경·히스테리시스 밴드).

⚠️ **이 표가 말하지 않는 것:** 색칠한 프리미티브뿐이고 텍스처도 스키닝도 없으며 그림자는
디렉셔널 라이트 하나뿐이다. 실제 씬에 대한 일반 주장으로 읽으면 안 된다 — 그건 페이즈 2
(저작된 레벨)의 몫이다.

### 실측이 가리키는 후보 (결정 아님)

1. **`MAX_OBJECTS` 자체.** 1024는 개인 규모 게임에도 낮다. 유니폼 버퍼를 키우거나 인스턴싱/
   스토리지 버퍼로 옮기는 것이 규모 축에서 가장 값싼 한 걸음이다. 그게 크다면 **최소한 잘릴 때
   경고라도** 내야 한다 — 지금은 침묵이 가장 큰 문제다.
2. **CSM / GPU 스키닝.** 천장을 올린 뒤에야 실제로 필요한지 알 수 있다.
3. **레벨 스트리밍.** 위 둘 다음의 문제.

**저작 쪽 별개 발견 — 해소됨 (2026-09-22):** `SpawnParams`는 `name`/`primitive`/트랜스폼/
`color`/`emissive`/`script`만 받아 **glTF 메시나 텍스처를 만들 수 없었고**, 게임 11개 중 어느
것도 호출하지 않았으며 실행하는 테스트도 없었다. 지금 `Bsengine.spawn`은 씬 파일의
`EntityDescriptor`를 JS 객체 철자로 그대로 받아 `spawn_scene_entities`(씬·프리팹과 같은 로더)를
탄다 — 씬이 저작할 수 있는 것(glTF·텍스처·물리·라이트·리플렉트 컴포넌트)은 스크립트도 만든다.
Unity `Instantiate` / Unreal `SpawnActor` / Godot `instantiate()`가 수렴하는 "인자 = 완전한 서술"
모델이다. `parent:`/`joint:`는 같은 호출 안의 엔티티끼리만 해석되므로(씬 파일과 같은 규칙) 기존
엔티티에 붙이려면 다음 틱에 `setParent`를 쓴다.

### 2. 오디오 — 해소됨 (2026-09-11)

2026-09-09판은 이 축을 "유일하게 손대지 않은 축, 856줄 그대로"로 적었다. **지금은
3,141줄이고 그때 '없음'으로 적은 세 가지가 전부 있다.**

| 2026-09-09판이 없다고 적은 것 | 지금 |
|---|---|
| 믹서 버스 | `assets/audio/buses.ron` — Master 루트 트리, 이름으로 선택, `setBusVolume` (#1837) |
| DSP 이펙트 | 버스별 체인 7종(reverb/filter/compressor/delay/distortion/EQ/panning) (#1838) |
| 오디오 오클루전 | 레이캐스트 + 로우패스 + 감쇠, Unreal의 `OcclusionInterpolationTime` 의미론 (#1839) |

여기에 **이 문서가 요구하지도 않았던 런타임 파라미터 제어**(#1840)가 더해졌다 — Unity의
exposed parameters에 해당하며, 세 레퍼런스 엔진이 모두 갖고 있던 것이다.

설계는 전부 세 엔진의 수렴점을 따랐다: 저작된 프로젝트 단위 에셋, Master로 합쳐지는 트리,
이름 기반 선택, 버스별 이펙트 체인. 갈리는 지점(미지의 버스 이름)에서는 Unreal의 Master
폴백을 택했다 — 오디오에서 가장 나쁜 실패 양상은 침묵이기 때문.

**남은 것:** 에디터 믹서 패널(Unity/Godot에는 있음), send/return 버스, 스냅샷/더킹.
전부 "있으면 좋은 것"이지 격차로 세울 만한 것은 아니다.

### 3. 렌더링 — item 43~50이 다루지 않은 것

소스 검색으로 부재를 확인한 항목:

- ~~**캐스케이드 섀도우 맵(CSM) 없음**~~ — **#1842/#1843으로 해소.** 절두체가 월드 원점에
  고정돼 있던 결함을 먼저 고치고(#1842) 캐스케이드 4개 + `[render]` 저작 + 경계
  크로스페이드를 넣었다(#1843).
- ~~**스크린스페이스 리플렉션 없음**~~ — **#1859로 해소**(뎁스 버퍼 레이 마칭 + 불투명
  패스가 쓰는 노멀/거칠기 버퍼, 기본 꺼짐). 원문은 item 48이 IBL과 라이트 프로브 GI를 넣었지만 SSR은
  별개다. **여전히 유효한 격차.**
- **GPU 스키닝 없음** — CPU LBS를 매 프레임 돌린다. 원본 문서의 "캐릭터 1~2개 규모용"이라는
  단서가 그대로 유효하며, 이것도 규모 격차의 일부다.
- ~~**데칼 없음**~~ — **#1856으로 해소.** Unity URP의 DBuffer(뎁스 프리패스 + 조명 전
  albedo 접기). 터레인 수신자와 노멀/거침기 데칼은 의도적 범위 밖.

### 4. 그 밖에

- **UI 프레임워크**: 254 → **551줄**. 앵커(#1841)로 해상도 독립성은 확보했다 —
  Unity `RectTransform`, Unreal UMG, Godot `Control`이 모두 쓰는 정규화 0~1 앵커와 같은
  모델이다. **남은 것은 레이아웃 컨테이너**(HBox/VBox/Grid): `UiState.widgets`가 아직
  평면 `Vec`이라 부모-자식 구조가 먼저 필요하고, 그래서 앵커보다 큰 작업이다.
  작은 구멍 하나 더 — `UiWidget::Image`는 Rust에 있으나 `setImage` op이 없어 게임에서
  도달할 수 없다.
  **위 두 줄 모두 해소됨**: 레이아웃 컨테이너는 #1844(행/열) + #1846(Grid) + #1851/#1852
  (스크롤), 이미지는 #1845.
- **네트워킹 RPC 프레임워크 없음** — item 56이 예측/보간/AOI를 넣어 "기초 수준"은
  벗어났지만 RPC는 여전히 없다. **착수 중**(신뢰 채널 + 전송 계층이 1번 PR, 스크립트
  표면이 2번 PR).
- ~~**다차원 블렌드 트리 없음**~~ — **#1850으로 해소.** 삼각분할 + 바리센트릭 가중치
  (Unreal·Godot 다수결).
- ~~**플랫폼 폭**: Windows/현재 개발 플랫폼만~~ — **Windows·Linux(Ubuntu)·macOS 셋 다 매 PR CI에서 검증된다**(#1871) — 빌드, 전체 테스트, #1869의 실제 창 스모크(winit이 창을 열고 5프레임을 그려 `draw_calls > 0`). **없음**: 모바일, 콘솔. ⚠️ **macOS는 부분 검증** — CI가 파일워처의 실제 버그 2개를 찾았다. **버그 1(경로 심볼릭 링크 불일치)은 #1872로 확정 해소**(측정 테스트가 CI에서 통과해 직접 증명됨). **버그 2(FSEvents가 같은 디렉터리 rename의 두 반쪽을 비신뢰적으로 보고)는 미해결** — 우리 코드 제어 밖으로 보이고, 로컬 macOS 없이 3번째 CI 왕복은 비용 대비 근거가 약해 정직하게 보류함. 관련 테스트 4개는 여전히 macOS에서만 `#[ignore]`, 근거는 `crates/bsengine-asset/src/watcher.rs`의 `resolve_watch_prefix` 문서 주석과 그 테스트들의 `ignore` 사유. ⚠️ Ubuntu 검증은 Xvfb + 소프트웨어 Vulkan(lavapipe)이라 실제 GPU·오디오 장치·Wayland는 여전히 미검증.

### 판정 (2026-09-11)

원본 문서와 그 갱신들이 지적한 격차는 **전부 닫혔다.** 오디오까지 닫히면서, 이 문서가
"격차"로 이름 붙일 수 있는 축은 사실상 남지 않았다.

**2026-09-09판의 권고가 실행됐고, 결과를 채점할 수 있다.** 그 판은 "개별 기능 목록보다
규모로 한 번 밀어보기가 정보량이 크다"고 적었다. 실제로 그렇게 했고(#1833~#1836), 절반은
맞고 절반은 틀렸다.

- **맞은 것:** 실험이 스스로 다음 작업을 만들어냈다. 1024 draw 천장(#1834), 섀도우
  캐스팅 포인트 라이트가 프레임의 95%(#1835), 섀도우 패스 인스턴싱(#1836) — 어느 것도
  기능 목록에서는 나오지 않았을 항목이다.
- **틀린 것:** 그 판이 근거로 삼은 수치가 **디버그 빌드**였다(위 1-c). "CPU 바운드라
  CSM·GPU 스키닝·스트리밍이 차례로 필요해질 것"이라는 예측은 릴리스에서 성립하지 않는다.
  1,238 엔티티 + 그림자 포인트 라이트 8개가 2.87ms다.

**그래서 다음 권고는 다르다.** 규모는 더 밀 이유가 약하다. 남은 것들은 성격이 둘로
갈린다:

1. **실제로 쓰이면 곧 불편해질 것** — UI 레이아웃 컨테이너(앵커만으로는 목록·메뉴를
   손으로 좌표 계산해야 함), 네트워킹 RPC. 둘 다 "있으면 좋은 것"이 아니라 그것 없이
   만들다 보면 매번 우회로를 짜게 되는 종류다.
2. **증명되지 않은 필요** — CSM, GPU 스키닝, 스트리밍, 다차원 블렌드 트리, 모바일/콘솔.
   릴리스 실측이 나온 지금, 이것들은 **필요해지는 콘텐츠를 먼저 만들어 보기 전에는
   착수할 근거가 없다.**

⚠️ 이 문서를 근거로 쓸 때의 규칙 하나가 이번 판에서 추가됐다: **성능을 말하는 줄은
어느 프로필에서 잰 것인지 밝혀야 한다.** 그러지 않은 줄은 2026-09-09판처럼 반대 방향의
결론을 만들어낼 수 있다.

---

## 2026-09-16 정정 — 위 목록에서 이미 닫힌 항목들

이 문서를 근거로 다음 작업을 고르다가, **"남은 격차"로 적힌 것 중 셋이 이미 닫혀
있었다**는 것을 소스 검색으로 확인했다. 2026-09-11판 이후 병합된 것들이다.

| 문서가 "없음"이라 적은 것 | 실제 |
|---|---|
| 캐스케이드 섀도우 맵 | #1842(절두체 고정 버그) + #1843(캐스케이드 4개)로 해소 |
| 다차원 블렌드 트리 | #1850(삼각분할 + 바리센트릭)으로 해소 |
| UI 레이아웃 컨테이너 / `setImage` | #1844·#1846·#1851·#1852 / #1845로 해소 |
| 오디오 믹서 패널 | #1853으로 해소 |
| 애니메이션 IK | **문서가 틀린 게 아니라 내가 틀렸다** — `bsengine-gltf/src/ik.rs`의
  `IkChain`/`IkChains`와 `bsengine-physics`의 `FootIkGround`가 이미 있다. 남은 건
  *풀바디* IK뿐 |

⚠️ **이 문서의 산문을 근거로 항목을 분류하지 말 것.** CSM(1-c 절)과 스크립팅 타입
안전성에 이어 **세 번째**다. 세 번 모두 "코드를 열어 확인"이 분류를 뒤집었고, 세 번 모두
문서 쪽이 뒤처져 있었다. 다음 작업을 고를 땐 이 표가 아니라 `grep`이 근거여야 한다.

### 남은 진짜 격차 (2026-09-16 기준, 전부 소스 검색으로 부재 확인)

- ~~**스크린스페이스 리플렉션 없음**~~ — #1859로 해소
- **데칼 없음**
- **GPU 스키닝 없음** — 단, '⚠️ 스케일 수치는 전부 디버그 빌드였다' 정정 이후 성능
  근거는 약하다. 릴리스에서 여우 100마리 CPU 스키닝이 문제가 되지 않는다
- **네트워킹 RPC 없음** — 착수 중
- **소프트바디/천 없음**
- **풀바디 IK 없음** (두 뼈 IK와 발 IK는 있음)
- ~~**에셋 스트리밍 없음**~~ — 씬 스트리밍은 #1866/#1867로 있음. 텍스처 밉 스트리밍 1단계는 #1885, 거리 기반 목표 밉·예산은 2단계(2026-09-26, 맨 위 절 참조)
- ~~**플랫폼 폭**: Windows만~~ — **Windows와 Linux(Ubuntu)는 매 PR CI에서 검증된다** — 빌드, 전체 테스트, 그리고 #1869의 실제 창 스모크(winit이 창을 열고 5프레임을 그려 `draw_calls > 0`). **없음: macOS**(CI 없음, 검증된 적 없음), 모바일, 콘솔. ⚠️ Ubuntu 검증은 Xvfb + 소프트웨어 Vulkan(lavapipe)이라 실제 GPU·오디오 장치·Wayland는 미검증.

---

## 2026-09-17 갱슴 — 네트워킹 RPC와 데칼

| 항목 | PR | 결과 |
|---|---|---|
| 오디오 및서 패널 | #1853 | 해소. 패널 8개 |
| 네트워킹 RPC | #1854 + #1855 | 해소. **신뢰 채널이 없던 게 진짜 원인이었다** — 세 엔진 모두 RPC 기본값이 reliable |
| 데칼 | #1856 | 해소. DBuffer(덩스 프리패스 + 조명 전 albedo 접기) |

### 남은 결과 (전부 부재를 grep으로 확인)

- 스토리밍
- SSR
- GPU 스키닝 (단, 릴리스 수치 이후 성능 근거는 약함)
- 소프트바디/천
- 풀바디 IK (두 변 IK와 발 IK는 이미 있음)
- ~~플랫폼 폭: Windows만~~ — Windows와 Linux는 CI 검증됨(#1869), macOS·모바일·콘솔은 없음
- 터레인 데칼 수신, 노멀/거침기 데칼 (#1856의 명시된 후속)

---

## 2026-09-17 (2) — 렌더링 축이 닫혔다

| 항목 | PR |
|---|---|
| 데칼 | #1856 + #1857(터레인 수신자) + #1858(노멀) |
| 스크린스페이스 리플렉션 | #1859 |

**이 문서가 "렌더링 격차"로 이름 붙였던 항목은 이제 없다.** CSM · SSR · 데칼 전부 해소.

### 남은 것 (전부 부재를 grep으로 확인)

- **GPU 스키닝** — 단 '⚠️ 스케일 수치는 전부 디버그 빌드였다'(디버그 오측정) 이후 성능 근거는 약하다 — 릴리스에서 CPU 스키닝 여우 100마리가 2.8ms로 문제되지 않는다. 규모 논거로만 유효.
  릴리스에서 CPU 스키닝 여우 100마리가 문제되지 않는다. 규모 논거로만 유효
- **소프트바디/천**
- **풀바디 IK** (두 뼈 IK와 발 IK는 이미 있음)
- **에셋 스트리밍**
- ~~**플랫폼 폭**: Windows만~~ — **Windows와 Linux(Ubuntu)는 매 PR CI에서 검증된다** — 빌드, 전체 테스트, 그리고 #1869의 실제 창 스모크(winit이 창을 열고 5프레임을 그려 `draw_calls > 0`). **없음: macOS**(CI 없음, 검증된 적 없음), 모바일, 콘솔. ⚠️ Ubuntu 검증은 Xvfb + 소프트웨어 Vulkan(lavapipe)이라 실제 GPU·오디오 장치·Wayland는 미검증.

### SSR의 명시된 한계 (나중에 발견되지 않도록)

- **언릿 커스텀 셰이더로 그린 표면은 노멀을 쓰지 않으므로 반사에 참여하지 않는다**(릿 커스텀 셰이더는 2026-11-06부터 참여). 저자의
  WGSL은 출력이 하나뿐이다
- **투명 표면은 노멀 버퍼에서 의도적으로 제외** — 유리의 노멀에서 추적한 반사는 유리
  뒤에 있는 것을 덮어쓴다
- 시간적/계층적 정제 없음. 픽셀당 레이 하나, 실패하면 페이드
