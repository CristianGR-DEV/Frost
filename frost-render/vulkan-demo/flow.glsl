// One group covers 16x16 native pixels. The search grid has 8, 12 or
// 16 samples per axis. The low-pass filter is evaluated in shared memory;
// no reduced frames or motion maps are transferred through the host.
shared ivec2 vectors[4];

ivec4 evaluate(ivec2 origin, ivec2 d, int samples, int width, int rank) {
    // Split odd motion into two integer offsets around the midpoint.
    ivec2 a = -(d/2), b = a+d;
    int count=0, sum=0, total=0;
    for (int j=0; j<samples; ++j) {
        int y = j*width/samples;
        for (int i=0; i<samples; ++i) {
            ivec2 p = ivec2(i*width/samples,y);
            if (any(greaterThanEqual(origin+p,size))) continue;
            total++;
            ivec2 local = origin+p-16*ivec2(gl_WorkGroupID.xy)+halo;
            int first = filtered[0][(local.y+a.y)*strideRGB+local.x+a.x];
            int second = filtered[1][(local.y+b.y)*strideRGB+local.x+b.x];
            bool ok = min(first,second)>=0;
            sum += ok ? abs(first-second) : 0;
            count += int(ok);
        }
    }
    // Maximum cross product 256*255*256 fits a signed int.
    if (count==0 || count*2<total) return ivec4(65536,1,999,0);
    return ivec4(sum,count,d.x*d.x+d.y*d.y,rank);
}

// Coarse motion is shared by a tile (or quadrant), not each object. At a
// stationary/moving boundary a textured stationary strip can otherwise be
// warped by its moving neighbour. Only override with zero motion when an
// exact RGB8 2x2 footprint containing this pixel agrees across both frames.
// The footprint must be inside the native frames, never edge-replicated.
// This is deliberately conservative; it cannot resolve arbitrary occlusion.
bool sameRGB(ivec2 local) {
    int idx=local.y*strideRGB+local.x;
    return tile[0][idx]==tile[1][idx];
}
bool stationary(ivec2 p, ivec2 local) {
    if (!sameRGB(local)) return false;
    for (int dy=-1; dy<=1; dy+=2) {
        if (p.y+dy<0 || p.y+dy>=size.y || !sameRGB(local+ivec2(0,dy))) continue;
        for (int dx=-1; dx<=1; dx+=2) {
            if (p.x+dx<0 || p.x+dx>=size.x) continue;
            if (sameRGB(local+ivec2(dx,0)) && sameRGB(local+ivec2(dx,dy))) return true;
        }
    }
    return false;
}

void main() {
    int lane = int(gl_LocalInvocationIndex);
    ivec2 start = 16*ivec2(gl_WorkGroupID.xy);
    int area=size.x*size.y;
    int side=16+2*halo;
    for (int i=lane; i<side*side; i+=64) {
        ivec2 pos=ivec2(i%side,i/side);
        ivec2 src=clamp(start+pos-halo,ivec2(0),size-1);
        int index=src.y*size.x+src.x;
        int dst=pos.y*strideRGB+pos.x;
        tile[0][dst]=LOAD_A(index,area);
        tile[1][dst]=LOAD_B(index,area);
    }
    barrier();
    for (int i=lane; i<side*side; i+=64) {
        ivec2 pos=ivec2(i%side,i/side);
        ivec2 src=start+pos-halo;
        bool valid=all(greaterThanEqual(src,ivec2(0))) && all(lessThan(src,size));
        // Box filter for reduced grids. Replicate the edge at the last tap.
        ivec2 h=2*pos;
        if (density<16) h=min(h+1,ivec2(2*side-2));
        int dst=pos.y*strideRGB+pos.x;
        filtered[0][dst]=valid ? luma(interpolate(0,h)) : -1;
        filtered[1][dst]=valid ? luma(interpolate(1,h)) : -1;
    }
    barrier();

    int stepSize=density==8 ? 2 : 1;
    int reach=radius/stepSize;
    int span=2*reach+1;
    ivec4 best=ivec4(65536,1,999,0);
    for (int i=lane; i<span*span; i+=64) {
        ivec2 d=(ivec2(i%span,i/span)-reach)*stepSize;
        ivec4 candidate=evaluate(start,d,density,16,i);
        if (better(candidate,best)) best=candidate;
    }
    scores[lane]=best;
    barrier();
    for (int s=32; s>0; s/=2) {
        if (lane<s) {
            ivec4 candidate=scores[lane+s];
            if (better(candidate,scores[lane])) scores[lane]=candidate;
        }
        barrier();
    }
    int winner=scores[0].w;
    ivec2 motion=(ivec2(winner%span,winner/span)-reach)*stepSize;
    if (refine!=0) {
        // Each quadrant checks a 3x3 neighbourhood, zero motion and axial offsets of two.
        // Finish reading the winner before reusing scores.
        barrier();
        if (lane<56) {
            int block=lane/14;
            int i=lane%14;
            ivec2 origin=start+8*ivec2(block%2,block/2);
            ivec2 d=i==9 ? ivec2(0) : motion+ivec2(i%3,i/3)-1;
            // Recover motion on the other side of a stationary/moving boundary.
            if (i>=10) {
                int signStep=(i%2==0) ? 2 : -2;
                d=motion+(i<12 ? ivec2(signStep,0) : ivec2(0,signStep));
            }
            d=clamp(d,ivec2(-radius),ivec2(radius));
            scores[lane]=evaluate(origin,d,8,8,(d.y+radius)*16+d.x+radius);
        }
        barrier();
        if (lane<4) {
            ivec4 choice=scores[14*lane];
            for (int i=1;i<14;++i) {
                ivec4 candidate=scores[14*lane+i];
                if (better(candidate,choice)) choice=candidate;
            }
            vectors[lane]=ivec2(choice.w%16,choice.w/16)-radius;
        }
        barrier();
    }
    for (int block=0;block<4;++block) {
        ivec2 offset=ivec2(gl_LocalInvocationID.xy)+8*ivec2(block%2,block/2);
        ivec2 p=start+offset;
        if (any(greaterThanEqual(p,size))) continue;
        ivec2 d=motion;
        if (refine!=0) d=vectors[block];
        if (any(notEqual(d,ivec2(0))) && stationary(p,offset+halo)) d=ivec2(0);
        synthesize(p,offset+halo,d);
    }
}
