"""Model native midpoint.comp and lane dirty OR, not a SPIR-V interpreter.

No desktop/capture/Vulkan access. Deterministic fixtures only.
"""
import random
from fractions import Fraction


def pixel(frame, w, h, x, y):
    return frame[min(h - 1, max(0, y))*w + min(w - 1, max(0, x))]


def sample(frame, w, h, x, y, d):
    lo_x, fx = divmod(x, d)
    lo_y, fy = divmod(y, d)
    hi_x, hi_y = lo_x + bool(fx), lo_y + bool(fy)
    a, b, c, e = (pixel(frame, w, h, i, j) for i, j in
                  ((lo_x, lo_y), (hi_x, lo_y), (lo_x, hi_y), (hi_x, hi_y)))
    return tuple(((a[k]*(d-fx)+b[k]*fx)*(d-fy) + (c[k]*(d-fx)+e[k]*fx)*fy + d*d//2)//(d*d)
                 for k in range(3))


def luma(rgb):
    return (77*rgb[0] + 150*rgb[1] + 29*rgb[2] + 128)//256


def loaded(frame, w, h, x, y, halo):
    return [pixel(frame, w, h, x+i, y+j)
            for j in range(-halo, 8+halo) for i in range(-halo, 8+halo)]


def lane_flag(a, b, w, h, x, y, halo, swapped):
    # Reproduce packed RGB8 storage and its cross-word/row loads. Logical
    # chronology is unchanged across the physical SWAP_SOURCES variant.
    buf = bytearray(v for c in (b+a if swapped else a+b) for v in c)
    buf.extend(bytes(-len(buf) % 4))
    words = [int.from_bytes(buf[i:i+4], 'little') for i in range(0, len(buf), 4)]

    def load(i):
        word, off = divmod(3*i, 4)
        v = words[word] >> (off*8)
        if off>1:
            v |= words[word+1] << (32-off*8)
        return v & 0xFFFFFF

    side, area = 8+2*halo, w*h
    dirty = 0
    for lane in range(64):
        lane_dirty = False
        for i in range(lane, side*side, 64):
            sx = min(w-1, max(0, x+i%side-halo))
            sy = min(h-1, max(0, y+i//side-halo))
            idx = sy*w+sx
            v, q = (load(idx+area), load(idx)) if swapped else (load(idx), load(idx+area))
            lane_dirty |= v != q
        dirty |= int(lane_dirty)
    return not dirty


def baseline_motion(a, b, w, h, x, y, r):
    # Native shader uses half-pixel bilinear luma; precompute the two
    # clipped pitches independently of the lane reduction.
    edx, edy = min(8,w-x), min(8,h-y)
    lights = []
    for frame in (a,b):
        values = {}
        for j in range(-r,15+r):
            for i in range(-r,15+r):
                sx,sy = 2*x+i,2*y+j
                if 0<=sx<=2*(w-1) and 0<=sy<=2*(h-1):
                    values[i,j] = luma(sample(frame,w,h,sx,sy,2))
        lights.append(values)
    first,second = lights
    winner = None
    for dy in range(-r,r+1):
        for dx in range(-r,r+1):
            cost,cnt = 0,0
            for j in range(edy):
                for i in range(edx):
                    aa = first.get((2*i-dx,2*j-dy))
                    bb = second.get((2*i+dx,2*j+dy))
                    if aa is not None and bb is not None:
                        cnt+=1; cost+=abs(aa-bb)
            if 2*cnt >= edx*edy and cnt:
                score = (Fraction(cost,cnt),dx*dx+dy*dy,(dy+r)*(2*r+1)+dx+r)
                if winner is None or score<winner[0]:
                    winner = (score,(dx,dy))
    assert winner is not None
    return winner[1]


def synth(a,b,w,h,x,y,motion,frac,epoch,avoid_ghosting):
    k,d=frac
    dx,dy=motion
    aa=(d*x-k*dx,d*y-k*dy)
    bb=(d*x+(d-k)*dx,d*y+(d-k)*dy)
    inside=lambda p:0<=p[0]<=d*(w-1) and 0<=p[1]<=d*(h-1)
    has_a,has_b=inside(aa),inside(bb)
    rgb=a[y*w+x]; tag=1
    if has_a:
        rgb=sample(a,w,h,*aa,d)
    if has_b:
        q=sample(b,w,h,*bb,d)
        if has_a:
            if all(abs(c-e)<=40 for c,e in zip(rgb,q)): tag=2
            if tag==1 and avoid_ghosting:
                rgb=(a if 2*k<=d else b)[y*w+x]
            else:
                rgb=tuple((c*(d-k)+e*k+d//2)//d for c,e in zip(rgb,q))
        else:
            rgb=q
    return (*rgb,tag|epoch)


def main():
    rng=random.Random(7550)
    cases=groups=static=active=slots_checked=0
    phases=[((1,2),), ((1,3),(2,3)), ((1,4),(1,2),(3,4)), ((1,31),(15,31),(30,31))]
    # Cover tiny dimensions, odd edges, far partial groups, local edits,
    # full motion, all-static textured pixels and equal-luma chromatic change.
    for w,h in ((1,1),(3,5),(8,8),(9,11),(15,17),(17,19),(31,17)):
        n=w*h
        for r in (0,1,3,8):
            if r>3 and n>512: continue
            for fractions in phases:
                for confidence in (False,True):
                    halo=max((r*max(k,d-k)+d-1)//d for k,d in fractions)
                    if confidence: halo=max(1,halo)
                    assert 8+2*halo<=24
                    a=[tuple(rng.randrange(256) for _ in range(3)) for _ in range(n)]
                    # Local edits allow equal tile+halo even when the frame changes.
                    choices=[a.copy()]
                    local=a.copy(); local[-1]=(255-local[-1][0], *local[-1][1:]); choices.append(local)
                    choices.append([(255-r,255-g,255-b) for r,g,b in a])
                    # Equal luma red/green. Must mark as dirty for any intersecting halo.
                    chroma=[(255,0,0)]*n; other=chroma.copy(); other[n//2]=(0,131,0)
                    assert luma(chroma[0])==luma(other[n//2])
                    for left,right in ((a,q) for q in choices):
                        cases+=1
                        for y in range(0,h,8):
                            for x in range(0,w,8):
                                groups+=1
                                exact=loaded(left,w,h,x,y,halo)==loaded(right,w,h,x,y,halo)
                                assert lane_flag(left,right,w,h,x,y,halo,False)==exact
                                assert lane_flag(left,right,w,h,x,y,halo,True)==exact
                                if not exact:
                                    active+=1; continue
                                static+=1
                                d=baseline_motion(left,right,w,h,x,y,r)
                                assert d==(0,0), (w,h,r,x,y,d)
                                for epoch in (0,8,252):
                                    for frac in fractions:
                                        for j in range(y,min(y+8,h)):
                                            for i in range(x,min(x+8,w)):
                                                off=synth(left,right,w,h,i,j,d,frac,epoch,confidence)
                                                on=synth(left,right,w,h,i,j,(0,0),frac,epoch,confidence)
                                                assert off==on==(*left[j*w+i],2|epoch)
                                                slots_checked+=1
                    for y in range(0,h,8):
                        for x in range(0,w,8):
                            exact=loaded(chroma,w,h,x,y,halo)==loaded(other,w,h,x,y,halo)
                            assert lane_flag(chroma,other,w,h,x,y,halo,False)==exact
                            assert lane_flag(chroma,other,w,h,x,y,halo,True)==exact
    # Explicit halo-only edit, e.g. moving HUD boundary outside nominal tile.
    a=[(7,8,9)]*(17*8); b=a.copy(); b[8]=(7,8,10)
    assert lane_flag(a,b,17,8,0,0,0,False)
    assert not lane_flag(a,b,17,8,0,0,1,False)
    print(f"PASS {cases} frame/radius/phase/confidence fixtures, {groups} groups: "
          f"{static} equal, {active} changed; {slots_checked} synthesized RGB/tag checks")
    print("PASS packed RGB8 both physical orders, partial tiles, chromatic changes, halo-only edit")
    print("CPU reference only; no shader execution or performance claims")


if __name__=="__main__":
    main()
