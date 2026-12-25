/* The wallpapers of this page. Each is one fragment shader; the name Wallarium comes as
   a texture and stands inside the picture, between its layers. */
(() => {
const HEAD = `#version 300 es
precision highp float;
out vec4 outc;
/* R: size, T: time, M: mouse, N: the name, B: its box, A: whether it is visible, K: 0 is the first screen, 1 a section with text,
   G: tint of the shade under text,
   U: sun xy, horizon, hour; V: moon; E: upper and lower edge of the world; Q: places under text, L: the brightness limit there */
uniform vec2 R; uniform float T; uniform vec2 M; uniform sampler2D N; uniform vec4 B; uniform float A;
uniform float K; uniform vec4 U; uniform vec2 V; uniform vec2 E; uniform vec4 Q[6]; uniform float L; uniform vec3 G;
vec2 R0; float asp, aa, tall;
/* r: letters, g: near glow, b: far glow */
vec3 nml(vec2 px,float lod){ vec2 u=(px-B.xy)/B.zw; if(A<=0.||u.x<0.||u.y<0.||u.x>1.||u.y>1.) return vec3(0.); return textureLod(N,u,lod).rgb*A; }
vec3 nm(vec2 px){ return nml(px,0.); }
vec2 ip(vec2 p){ return vec2(p.x*R.y+.5*R.x, .5*R.y-p.y*R.y); }
float ss(float a,float b,float x){ return smoothstep(a,b,x); }

#define uMouse vec2(M.x,-M.y)
`;
/* Shared by the forest and the rain: noise and shapes */
const LIB1 = `
float h1(float n){ n=fract(n*.1031+.1137); n*=n+33.33; n*=n+n; return fract(n); }
float h2(vec2 p){ vec3 q=fract(p.xyx*.1031); q+=dot(q,q.yzx+33.33); return fract((q.x+q.y)*q.z); }
vec2 h22(vec2 p){ float n=h2(p); return vec2(n,h2(p+n+7.1)); }
float ns(vec2 p){ vec2 i=floor(p),f=fract(p); f=f*f*(3.-2.*f);
  return mix(mix(h2(i),h2(i+vec2(1,0)),f.x),mix(h2(i+vec2(0,1)),h2(i+vec2(1,1)),f.x),f.y); }
float n1(float x){ float i=floor(x),f=fract(x); f=f*f*(3.-2.*f); return mix(h1(i),h1(i+1.),f); }
float fbm(vec2 p){ float s=0.,a=.5; for(int i=0;i<5;i++){ s+=a*ns(p); p=mat2(1.6,1.2,-1.2,1.6)*p; a*=.5; } return s; }
float f1(float x){ return n1(x)*.55+n1(x*2.3+7.)*.27+n1(x*5.1+3.)*.12+n1(x*11.7)*.06; }
`;
/* Shared by the sea, the aurora, the dunes and the deep */
const LIB2 = `
vec3 hex(int c){ return vec3(float((c>>16)&255), float((c>>8)&255), float(c&255))/255.; }
float h1(float n){ return fract(sin(n*127.1)*43758.5453); }
float h2(vec2 p){ vec3 q=fract(vec3(p.xyx)*.1031); q+=dot(q,q.yzx+33.33); return fract((q.x+q.y)*q.z); }
float noise(vec2 p){ vec2 i=floor(p), f=fract(p); f=f*f*(3.-2.*f);
  return mix(mix(h2(i),h2(i+vec2(1,0)),f.x), mix(h2(i+vec2(0,1)),h2(i+vec2(1,1)),f.x), f.y); }
float fbm(vec2 p){ return noise(p)*.55 + noise(p*2.1+7.)*.28 + noise(p*4.3+3.)*.17; }
float below(float y, float f){ return smoothstep(aa, -aa, y-f); }

float stars(vec2 p, float t){
  vec2 g=p*26., i=floor(g), f=fract(g)-.5; float r=h2(i);
  if(r<.8) return 0.;
  vec2 o=(vec2(h2(i+3.),h2(i+9.))-.5)*.7;
  return smoothstep(.09*(r-.6),0.,length(f-o))*(.55+.45*sin(t*1.3+r*80.));
}

`;
const TAIL = `
float gr(vec2 p){ vec3 q=fract(p.xyx*.1031); q+=dot(q,q.yzx+33.33); return fract((q.x+q.y)*q.z); }
/* The wave between worlds: the same curve for the upper and the lower one */
float wave(float e,float x){ float s=min(1.,.35+asp*.4)*(.42+.58*sin(3.1416*clamp(e,0.,1.)));
  return .5-e+s*(.030*sin(x*3.1+T*.5)+.016*sin(x*6.7-T*.8+1.)+.025*exp(-pow(x-M.x*asp*.5,2.)*10.)); }
vec3 calm(vec3 c,float lim,float q){ vec3 x=pow(c,vec3(2.2)); float l=dot(x,vec3(.2126,.7152,.0722)), k;
  if(lim>0.){ k=pow(1.+pow(l/lim,4.),-.25); x=mix(x*k,G*l*k,.75*(1.-k)); }
  else { k=clamp((pow(pow(-lim,4.)+l*l*l*l,.25)-l)/max(1.-l,.01),0.,1.); x=mix(x,vec3(1.,.93,.82),k); }
  return mix(c,pow(x,vec3(1./2.2)),q); }
void main(){ vec2 px=gl_FragCoord.xy; R0=R; asp=R.x/R.y; aa=.9/R.y; tall=smoothstep(1.,.65,asp); vec2 p=(px-.5*R)/R.y;
  float d0=wave(E.x,p.x)-p.y, d1=p.y-wave(E.y,p.x);
  if((E.x>-5.&&d0<0.)||(E.y<5.&&d1<0.)) discard;
  vec3 c=clamp(scene(p,px/R),0.,1.);
  /* Bright places are dimmed under text, so that it is readable on any wallpaper */
  float q=0., q0=0.; for(int i=0;i<6;i++){ vec2 d=max(Q[i].xy-px,px-Q[i].zw); float m=smoothstep(.075*R.y,0.,max(d.x,d.y))*step(Q[i].x,Q[i].z-1.); if(i==0&&K>.5) q0=m; else q=max(q,m); }
  if(q0>0.) c=calm(c,L>0.?L*1.8:L,q0); // the heading is large and needs less
  if(q>0.) c=calm(c,L,q);
  if(E.x>-5.) c=mix(c,vec3(1.),.75*smoothstep(.004,aa,d0)+.22*exp(-d0*45.));
  if(E.y<5.){ float s=.35+.4*min(asp,1.6); float f=d1-s*(.020+.012*sin(p.x*4.3-T*.6+2.))*.8; c=mix(c*(1.-.22*exp(-max(f,0.)*18.)),mix(c,vec3(1.),.30),smoothstep(aa,-aa,f)); c=mix(c,vec3(1.),.75*smoothstep(aa*2.,0.,d1)); }
  c+=(gr(px+fract(T)*61.)-.5)/90.; outc=vec4(c,1.); }`;

const S = {};

/* The sea. Hour: 0 day, .35 sunset, .6 dusk, 1 night */
S.sea = LIB2 + `
vec3 hour(int a,int b,int c,int d){
  float h=U.w; vec3 r=mix(hex(a),hex(b),smoothstep(0.,.35,h));
  r=mix(r,hex(c),smoothstep(.35,.6,h)); return mix(r,hex(d),smoothstep(.62,.95,h)); }

float swell(float x,float i,float t,float mx){
  float k=1.+i*.16, s=i*2.7;
  float a=.012+.0085*i;
  float y=sin(x*(3.4/k)+s+t*(.22+.05*i))*a + sin(x*(6.1/k)-s*1.7-t*(.31+.04*i))*a*.42 + sin(x*1.3+s*3.+t*.13)*a*.9;
  float d=x-mx; return y + exp(-d*d*9.)*(.006+.0055*i); }

vec3 sea(vec2 p, float t){
  vec2 m=uMouse;
  float hy=U.z;
  vec3 top=hour(0x1f5fd8,0x5a1a6a,0x231a68,0x050720), mid=hour(0x2f80e8,0xc9384a,0x8b47d6,0x131f57),
       low=hour(0x4ba3ee,0xf2803a,0xff6fa6,0x2f4fa6), hor=hour(0x9adcf6,0xffd27a,0xffc08a,0x6f93e0);
  vec3 far=mix(hour(0x6fe3e6,0xffb45e,0x7be0ff,0x4f9be6),hour(0x4cc0e8,0xff8a5a,0xc78cff,0x5a78e6),smoothstep(-.42,.2,p.x/asp)), mdl=hour(0x1f8fd6,0xc93a5c,0x5b5cf0,0x2747a0), nea=hour(0x083a8c,0x4a0f45,0x1d1258,0x070b2a);
  float y=p.y-hy+.15*K; // in the sections the sky is deep at once: the heading is on it
  vec3 c=mix(hor,low,smoothstep(0.,.13,y)); c=mix(c,mid,smoothstep(.08,.36,y)); c=mix(c,top,smoothstep(.28,.68,y));

  float night=smoothstep(.72,1.,U.w);
  c+=stars(p-m*.006,t)*smoothstep(.12,.4,y)*(night+.35*smoothstep(.45,.62,U.w));

  // the sun: a disc and flat rings of light
  vec2 sp=U.xy-m*.014; float R=min(.17,asp*.2);
  float sd=length(p-sp);
  vec3 sunT=hour(0xffffff,0xfff0a8,0xffe08a,0xffc070), sunB=hour(0xfff0b0,0xff9a3c,0xff5f86,0xff5f86);
  for(int i=1;i<5;i++){ float rr=R*(1.+float(i)*.42+.03*sin(t*.5-float(i)*.9));
    c=mix(c,mix(hor,sunT,.4),below(sd,rr)*.105*(1.-night)); }
  c+=sunB*exp(-sd*4.)*.18*(1.-night);
  c=mix(c,mix(sunB,sunT,smoothstep(-R,R*.8,p.y-sp.y)),below(sd,R));

  // the moon
  vec2 mp=V-m*.012; float md=length(p-mp), mr=R*.62;
  c+=hex(0x7fa4ff)*exp(-md*5.)*.35*night;
  for(int i=1;i<4;i++) c+=hex(0x7fa4ff)*below(md,mr*(1.+float(i)*.55))*.045*night;
  float mk=below(md,mr); vec3 mc=mix(hex(0xcfdcff),hex(0xfffdf0),smoothstep(-mr,mr,p.y-mp.y+(p.x-mp.x)));
  mc-=.09*smoothstep(.5,.7,fbm((p-mp)*22.)); c=mix(c,mc,mk*smoothstep(.7,.85,U.w));

  // long flat clouds
  for(int i=0;i<2;i++){ float fi=float(i);
    vec2 q=vec2((p.x-m.x*(.01+.012*fi))*(1.1+fi*.5)+t*(.006+.004*fi)+fi*9., p.y*(9.+fi*3.));
    float n=fbm(q)+.18*noise(q*vec2(5.,2.)); float band=smoothstep(.0,.1,y)*smoothstep(.42,.12,y);
    float cl=smoothstep(.62,.70,n)*band;
    vec3 cc=mix(mix(low,hor,.75),mid,smoothstep(.02,.3,y)); cc=mix(cc,sunT,.45*exp(-sd*4.)*(1.-night));
    c=mix(c,cc,cl*(.55-.2*fi)*(1.-.8*below(sd,R*1.02))); }

  // waves; the name stands in the water between the second and the third
  float em=B.z/6.6/R0.y, wh=em*.74;
  float wb=.5-(B.y+.6545*B.w)/R0.y+.004*sin(t*.6); // the bottom line of the name
  vec2 lx=night>.5?mp:sp;
  for(int i=0;i<8;i++){
    float fi=float(i);
    if(i==2&&A>0.){
      float v=(p.y-wb)/wh;
      float a=nm(ip(p+vec2(m.x*.02+.0026*sin(p.y*40.+t*1.4)*smoothstep(.35,0.,v),m.y*.006-.004*sin(t*.6)))).r;
      c=mix(c,mix(hour(0xeafcff,0xffe3b0,0xffe0ee,0xbcd0ff),vec3(1.),smoothstep(.1,.6,v)),a);
    }
    float depth=pow(fi/7.,1.25);
    float base=hy-.012-depth*.36+(i==2?.012:i==3?.022:i==4?.01:0.);
    float x=p.x+m.x*(.006+.012*fi);
    float f=base+swell(x,fi,t,m.x*asp*.5);
    float cov=below(p.y,f);
    if(cov>0.){
      float d=f-p.y;
      vec3 w=fi<3.5?mix(far,mdl,fi/3.5):mix(mdl,nea,min(1.,(fi-3.5)/3.));
      w=mix(w,mix(far,hor,.35),.42*exp(-d*(26.-fi*1.6))*(1.-depth*.72));
      w=mix(w,nea,.25*smoothstep(.0,.16,d));
      // the path of light
      float col=exp(-pow((p.x-lx.x+m.x*.02)/(.10+.10*depth+.05),2.));
      vec2 g=vec2(x*(15.-fi*1.1)+sin(d*60.+fi),(d)*(150.-fi*13.)-t*.5+fi*5.);
      float gl=smoothstep(.70,.80,noise(g)+.10*sin(t*1.7+x*30.+fi*2.));
      vec3 lc=mix(sunT,sunB,.25*depth); lc=mix(lc,hex(0xdfe8ff),night);
      w=mix(w,lc,gl*col*(.95-.62*depth));
      // reflection of the name in the near waves
      if(i>=2&&i<7&&A>0.){
        float ry=(wb-p.y)/wh*.8+.10;
        vec2 q=vec2(p.x+m.x*.02+(.006+.014*ry)*sin(p.y*46.+t*1.3+x*3.),wb+wh*(ry+.02*sin(x*9.+t*.7)));
        w=mix(w,mix(far,vec3(1.),.35),nml(ip(q),2.).r*.42*(1.-smoothstep(.1,.95,ry)));
      }
      w=mix(w,lc,smoothstep(.0032,.0,d)*(.25+.65*col)*(1.-depth*.6));
      c=mix(c,w,cov);
    }
  }
  return c;
}


vec3 scene(vec2 p,vec2 uv){ return sea(p,T); }`;

/* Aurora */
S.winter = LIB2 + `
float hill(float x,float s){ return .05*sin(x*1.7+s*4.1)+.026*sin(x*3.9+s*9.7)+.008*sin(x*9.+s); }
float spruce(vec2 q,float h,float sway){
  float y=q.y/h; if(y<-.1||y>1.) return 0.;
  q.x-=sway*y*y*h; float k=fract(y*6.5+.15);
  float w=h*.20*(1.03-y)*(.55+.45*(1.-k)); w=max(w,h*.012);
  return smoothstep(aa,-aa,abs(q.x)-w); }
float forest(vec2 p,float s,float base,float cell,float hh,float t){
  float m=below(p.y,base+hill(p.x,s));
  if(p.y>base+.09+hh*1.3||m>=1.) return m;
  for(int r=0;r<2;r++){ float fr=float(r), x=p.x/cell+fr*.5; float id=floor(x);
    for(int j=-1;j<2;j++){ float c=id+float(j), n=h1(c+s*31.+fr*57.);
      float cx=(c+.5-fr*.5+(n-.5)*.6)*cell;
      float h=hh*(.45+.85*h1(c*1.7+s+fr*11.))*step(.12,n);
      if(h>0.) m=max(m,spruce(p-vec2(cx,base+hill(cx,s)-.006),h,.03*sin(t*.7+c))); } }
  return m; }

vec3 winter(vec2 p,float t){
  vec2 m=uMouse; float y=p.y+.5;
  vec3 c=mix(hex(0x2f8f9a),hex(0x0f4560),smoothstep(.2,.52,y)); c=mix(c,hex(0x071a3a),smoothstep(.42,.8,y)); c=mix(c,hex(0x040a22),smoothstep(.75,1.,y));
  c+=stars(p-m*.005,t)*smoothstep(.4,.8,y);
  // the aurora
  for(int i=0;i<3;i++){ float fi=float(i); vec2 q=p-m*(.01+.008*fi);
    float b=.13+.085*fi+.075*sin(q.x*(1.9-.3*fi)+t*.11+fi*2.1)+.05*sin(q.x*4.3-t*.17+fi);
    float d=q.y-b; float ray=.35+.65*noise(vec2(q.x*(24.+fi*9.)+sin(q.x*3.+t*.2)*3.,t*.22+fi*5.));
    float a=(d>0.?exp(-d*(7.+fi)):exp(d*75.))*ray*(.45+.55*noise(vec2(q.x*1.6-t*.05,fi*7.)));
    c+=mix(hex(0x35ffb0),hex(0x8b5cff),smoothstep(.0,.24,d+fi*.05))*a*(.50-.10*fi); }
  float R=min(.07,asp*.09); vec2 mp=vec2(.36*asp,.33)-m*.01; float md=length(p-mp);
  c+=hex(0xbfeaff)*exp(-md*9.)*.35; c=mix(c,hex(0xf2fbff)-.08*smoothstep(.45,.7,fbm((p-mp)*30.)),below(md,R));
  // on the first screen the ground is higher: the picker is below it
  vec2 p0=p; p.y-=(1.-K)*mix(.168,.30,tall);
  // ridges of forest with fog between them
  float P=m.x;
  c=mix(c,hex(0x1f6a7c),forest(p+vec2(P*.012,0.),1.,-.20,.030,.075,t));
  c=mix(c,hex(0x3a93a0),.45*exp(-pow((p.y+.23)*13.,2.))*(.6+.6*fbm(vec2(p.x*2.-t*.03,2.))));
  { vec3 n=nm(ip(p0+m*.012)); c+=hex(0x7fffe0)*n.b*.10; c=mix(c,mix(hex(0xbdf3ee),vec3(1.),smoothstep(-.02,.2,p0.y)),n.r); }
  c=mix(c,hex(0x11475c),forest(p+vec2(P*.022,0.),2.3,-.28,.052,.13,t));
  c=mix(c,hex(0x2b7f90),.45*exp(-pow((p.y+.33)*12.,2.))*(.5+.7*fbm(vec2(p.x*2.4+t*.04,6.))));
  c=mix(c,hex(0x0a2a40),forest(p+vec2(P*.036,0.),4.4,-.385,.088,.21,t));
  // a clearing with a cabin
  vec2 q=p+vec2(P*.05,0.); float sx=q.x; float g=-.435+.022*sin(sx*2.3+1.)+.01*sin(sx*5.1);
  vec2 hq=q-vec2(.33*asp,-.425); hq.y+=.0;
  c+=hex(0xff9a3c)*exp(-length((hq-vec2(-.005,.022))*vec2(1.,1.3))*15.)*(.55+.06*sin(t*5.)+.05*sin(t*8.3));
  vec2 sm=hq-vec2(.028,.10); if(sm.y>0.) c=mix(c,hex(0x9fd0d6),.35*smoothstep(.012+sm.y*.1,0.,abs(sm.x-.02*sin(sm.y*22.-t*.8)-sm.y*.25))*exp(-sm.y*9.));
  float body=step(abs(hq.x),.05)*step(-.03,hq.y)*step(hq.y,.045);
  c=mix(c,hex(0x1a1220),body);
  float win=step(abs(hq.x+.02),.012)*step(abs(hq.y-.02),.012)+step(abs(hq.x-.02),.012)*step(abs(hq.y-.02),.012);
  c=mix(c,hex(0xffc261),min(win,1.));
  float ch=step(abs(hq.x-.028),.007)*step(.05,hq.y)*step(hq.y,.10); c=mix(c,hex(0x140e1a),ch);
  float roof=below(hq.y,.092-abs(hq.x)*.8)*step(.036,hq.y-(-.0))*step(abs(hq.x),.070); c=mix(c,hex(0xd8f3f6),roof);
  float snow=below(p.y,g); vec3 sc=mix(hex(0x8fc6cf),hex(0x1b5468),smoothstep(0.,.10,g-p.y));
  sc=mix(sc,hex(0xffc98a),.8*exp(-length((q-vec2(.33*asp,-.46))*vec2(5.,16.))));
  c=mix(c,sc,snow);
  // snow
  p=p0;
  for(int i=0;i<5;i++){ float fi=float(i), sc2=16.-fi*2.7; vec2 u=(p+m*(.01+.02*fi))*sc2; u.y+=t*(.55+.12*fi); u.x+=sin(t*.35+fi*2.+u.y*.35)*.5+t*.12;
    vec2 id=floor(u), f=fract(u)-.5; float r=h2(id+fi*17.);
    vec2 o=(vec2(r,h2(id+5.+fi))-.5)*.7; c+=vec3(.85,.96,1.)*smoothstep(.030+.022*r,.0,length(f-o))*step(.45,r)*(.35+.13*fi); }
  return c; }


vec3 scene(vec2 p,vec2 uv){ return winter(p,T); }`;

/* Morning in the dunes */
S.dunes = LIB2 + `
float dune(float x,float s){ float a=sin(x*1.15+s*2.4), b=sin(x*2.3+s*5.3+.9*a); return .085*(1.-abs(b))*1.+.05*a; }
vec4 balloon(vec2 p,float r,vec3 a,vec3 b){
  vec2 q=p/r; float k=q.y<0.?1.+q.y*q.y*-.28:1.; float d=length(vec2(q.x/k,q.y*(q.y<0.?.80:1.)))-1.;
  float e=aa/r; float m=smoothstep(e,-e,d); vec3 c=vec3(0.);
  float u=q.x/(k*sqrt(max(.02,1.-pow(q.y*(q.y<0.?.8:1.),2.))));
  float st=step(.5,fract(asin(clamp(u,-1.,1.))*1.12+.25)); c=mix(a,b,st); c*=.80+.28*smoothstep(-1.,1.,q.x*.7+q.y*.5+.3);
  float bk=step(abs(q.x),.17)*step(abs(q.y+1.68),.13); float rope=smoothstep(e*1.2,0.,abs(abs(q.x)-(.17+(q.y+1.55)*.22)))*step(-1.56,q.y)*step(q.y,-1.1);
  c=mix(c,hex(0x5a2340),max(bk,rope)*(1.-m)); return vec4(c,max(m,max(bk,rope))); }
vec3 dunes(vec2 p,float t){
  vec2 m=uMouse; float y=p.y+.5;
  vec3 c=mix(hex(0xfff0cf),hex(0xffd3b8),smoothstep(.3,.5,y)); c=mix(c,hex(0xa9e2dd),smoothstep(.45,.78,y)); c=mix(c,hex(0x63c7d6),smoothstep(.75,1.05,y));
  vec2 sp=vec2(-.30*asp,.13)-m*.012; float sd=length(p-sp), R=min(.12,asp*.15);
  for(int i=1;i<5;i++) c=mix(c,hex(0xfffbe8),below(sd,R*(1.+.5*float(i)+.03*sin(t*.5+float(i)))) *.17);
  c=mix(c,hex(0xfffef5),below(sd,R));
  float cl=smoothstep(.6,.7,fbm(vec2(p.x*1.2+t*.008,p.y*10.))) *smoothstep(.35,.6,y)*smoothstep(1.,.7,y); c=mix(c,vec3(1.,.98,.94),cl*.6);
  float s=min(1.,asp*.9);
  for(int i=3;i>=0;i--){ float fi=float(i);
    if(i==0){ vec3 n=nm(ip(p+m*.012)); c=mix(c,mix(hex(0xe0476a),hex(0x6a1d57),smoothstep(-.12,.13,p.y)),n.r); }
    vec2 bp=vec2(i==0?.335:i==1?.43:i==2?.455:.235, i==0?.27:i==1?.16:i==2?.36:.41);
    if(K<.5&&tall<.5) bp=i==0?vec2(.215,.235):i==1?vec2(-.09,.30):i==2?vec2(.40,.33):vec2(.05,.38);
    if(tall>.5) bp=i==0?vec2(.04,.415):i==1?vec2(-.18,.45):vec2(9.);
    float r=(i==0?.062:i==1?.028:i==2?.034:.018)*s;
    bp.x=bp.x*asp+.02*sin(t*.07+fi*2.); bp.y+=.012*sin(t*.23+fi*1.8); bp-=m*(.012+r*.5);
    vec4 b=balloon(p-bp,r,i==1?hex(0x8d3a86):hex(0xff5a5f),i==0?hex(0xfff1d6):i==1?hex(0xffc05a):hex(0xffb347)); c=mix(c,b.rgb,b.a); }
  vec2 p0=p; p.y-=(1.-K)*mix(.07,.20,tall);
  for(int i=0;i<5;i++){ float fi=float(i), k=1.-fi*.13; float x=(p.x+m.x*(.01+.014*fi))*k*1.25;
    float base=-.155-fi*.075; float f=base+dune(x,fi*1.9+1.)*(.8+.18*fi);
    float d=f-p.y; if(d>-aa){
      float e=.02+d*.55; float sl=(dune(x+.02+e*.5,fi*1.9+1.)-dune(x-.02+e*.5,fi*1.9+1.))/.04;
      float sh=smoothstep(-.012,.012,-sl-.03);
      vec3 lit=mix(hex(0xffd9a0),hex(0xff9a5e),fi/4.), dk=mix(hex(0xf7a088),hex(0xb8375f),fi/4.);
      vec3 w=mix(lit,dk,sh*.9); w*=1.-.05*smoothstep(.3,.8,sin((d*90.+sin(x*14.)*1.5+x*20.))*.5+.5)*fi*.25;
      w=mix(w,hex(0xffe9cc),.35*exp(-d*30.)*(1.-fi*.15));
      c=mix(c,w,smoothstep(-aa,aa,d)); } }
  // sand in the wind
  for(int i=0;i<3;i++){ float fi=float(i); vec2 u=vec2(p.x*7.-t*(.8+.3*fi),p.y*24.+sin(p.x*4.+t+fi)*.8+fi*8.); vec2 id=floor(u), f=fract(u)-.5; float r=h2(id+fi);
    c=mix(c,hex(0xfff4dc),smoothstep(.22,0.,length(f*vec2(.5,2.4)))*step(.86,r)*smoothstep(.0,-.2,p.y)*.6); }
  return c; }


vec3 scene(vec2 p,vec2 uv){ return dunes(p,T); }`;

/* Rain on the glass */
S.rain = LIB1 + `
vec3 pal(float h){ return h<.28?vec3(1.,.36,.55):h<.5?vec3(1.,.62,.26):h<.68?vec3(.30,.78,1.):h<.84?vec3(.62,.42,1.):vec3(1.,.86,.62); }
vec3 city(vec2 p,float b){
  vec3 c=mix(vec3(.10,.045,.15),vec3(.018,.03,.085),ss(-.35,.45,p.y));
  c+=vec3(.62,.13,.30)*exp(-pow((p.y+.16)*3.6,2.))*.62+vec3(.05,.10,.30)*exp(-pow((p.y+.42)*5.,2.));
  for(int k=0;k<3;k++){ float f=float(k), s=mix(5.6,11.,f/2.); vec2 q=p*s+vec2(f*3.7+M.x*.10*(3.-f),f*1.3); vec2 g=floor(q);
    for(int j=0;j<9;j++){ vec2 o=vec2(mod(float(j),3.)-1.,floor(float(j)/3.)-1.); vec2 id=g+o; vec2 r=h22(id+f*17.);
      float hy=(id.y+.5-f*1.3)/s; float on=step(.20+.62*ss(-.16,.36,hy),h2(id+f*31.)); if(on<.5) continue;
      vec2 ct=id+.5+(r-.5)*.8; float rad=mix(.10,.34,b)*(.45+.75*r.x); float d=length(q-ct);
      float e=mix(.05,.07,b); float disc=ss(rad+e,rad-e,d); float ring=disc*ss(rad*.55,rad,d);
      float tw=.72+.28*sin(T*(.4+r.y)+r.x*40.);
      c+=pal(h2(id+5.3))*(disc*.42+ring*.30)*tw*mix(1.9,1.35,b)*mix(.75,.95,f/2.); } }
  /* cars below */
  for(int i=0;i<7;i++){ float f=float(i); float dir=mod(f,2.)*2.-1.; float x=mod(f*.53+dir*T*(.035+.012*f),2.8)-1.4;
    float d=length(p-vec2(x,-.335-.028*mod(f,3.))); float rr=mix(.012,.036,b); c+=(dir>0.?vec3(1.,.16,.16):vec3(1.,.9,.68))*ss(rr+.008,rr-.004,d)*.62; }
  return c; }
/* returns the shift (xy) and how clear the wiped trail is (z) */
vec3 drops(vec2 p,float t){
  vec2 q=p*vec2(9.,2.4); float col=floor(q.x); q.y+=t*.30+h1(col)*7.; vec2 id=vec2(col,floor(q.y)); vec2 g=fract(q)-.5; vec2 r=h22(id);
  float w=p.y*22.; float x=(r.x-.5)*.62+(.36-abs((r.x-.5)*.62))*pow(abs(sin(w)),3.)*sin(w*.5+r.y*6.)*.34;
  float tt=fract(t*(.6+r.y*.5)*.42+r.y); float y=.42-.84*(tt<.82?tt*tt*.35/.67:mix(.35,1.,(tt-.82)/.18));
  vec2 d=(g-vec2(x,y))*vec2(1.,3.75)/vec2(1.); d.y-=max(0.,.0); float L=length(d); float m=ss(.155,.09,L);
  float up=ss(-.03,.04,g.y-y); float tr=ss(.115*sqrt(clamp(1.-(g.y-y)*1.1,0.,1.)),.03,abs(g.x-x))*up*ss(.55,.1,g.y-y);
  vec2 dd=vec2(g.x-x,(fract(g.y*9.+r.x)-.5)*.42); float bead=ss(.085,.04,length(dd))*up*ss(.6,.0,g.y-y);
  vec2 o=d*m*1.9+dd*bead*1.5; return vec3(o,max(tr,m)); }
vec3 stat(vec2 p,float t){ vec2 q=p*34.; vec2 id=floor(q),g=fract(q)-.5; vec2 r=h22(id); vec2 d=g-(r-.5)*.6; float life=fract(t*.05+r.x*9.); float s=mix(.06,.30,r.y*r.y)*ss(0.,.05,life)*ss(1.,.6,life); float m=ss(s,s*.4,length(d))*step(.45,h2(id+9.)); return vec3(d*m*2.6,m); }
vec3 glass(vec2 p){ vec3 a=drops(p,T); vec3 b=drops(p*1.75+vec2(4.3,1.7),T*1.15); vec3 s=stat(p,T); return vec3(a.xy+b.xy*.8+s.xy*.8,max(max(a.z,b.z),s.z)); }
vec3 scene(vec2 p,vec2 uv){
  vec3 g=glass(p); vec2 o=-g.xy*.55; float clear=clamp(g.z,0.,1.);
  vec3 c=city(p+o,mix(1.,.30,clear));
  float fog=(1.-clear); c=mix(c,vec3(.20,.17,.29)*(.75+.5*fbm(p*2.2+vec2(T*.01,0.))),fog*.16); c+=clear*vec3(.045,.035,.075);
  vec3 n=nm(ip(p+o*.10)); float fl=.94+.06*sin(T*9.)*step(.93,n1(T*1.3));
  c*=1.-max(n.g*.45,min(n.b*1.1,.6));
  c+=vec3(1.,.16,.42)*n.b*.62*fl+vec3(1.,.28,.50)*n.g*.55*fl; c=mix(c,vec3(1.,.90,.92),n.r*.97*fl);
  float hi=ss(.10,.26,g.y)*clear; c+=vec3(.75,.85,1.)*hi*.28; c*=1.-ss(.08,.3,-g.y)*clear*.25;
  c*=1.-.55*pow(length(uv-.5)*1.2,2.6); return c; }`;

/* Jellyfish */
S.deep = LIB2 + `
vec4 jelly(vec2 p,vec2 o,float s,float ph,vec3 col,vec3 rim){
  float t=T*.85+ph; float pu=sin(t); vec2 q=(p-o)/s; float tilt=.22*sin(T*.21+ph); q=mat2(cos(tilt),-sin(tilt),sin(tilt),cos(tilt))*q;
  if(abs(q.x)>2.||q.y>1.6||q.y<-5.2) return vec4(0.);
  float W=1.+.13*pu, H=.86-.10*pu; vec3 c=vec3(0.); float a=0.;
  vec2 e=vec2(q.x/W,q.y/H); float d=length(e); float lip=-.10+.055*cos(q.x/W*18.+ph)+.10*e.x*e.x;
  float in_=ss(1.02,.985,d)*ss(lip-.03,lip+.03,e.y); float edge=pow(clamp(d,0.,1.),5.);
  float ribs=.5+.5*cos(e.x/max(sqrt(1.-e.y*e.y*.85),.15)*16.);
  c+=in_*(col*(.20+.30*edge)+rim*edge*.95+col*ribs*.13*ss(1.,.1,e.y)); a+=in_*(.32+.5*edge);
  c+=in_*rim*ss(.10,.0,abs(e.y-lip-.03))*.75;
  float org=0.; for(int i=0;i<4;i++){ float f=(float(i)-1.5)*.27; org+=ss(.045,.0,abs(length((e-vec2(f,.36-abs(f)*.25))*vec2(1.,1.25))-.135)); } c+=in_*org*rim*.55;
  vec2 sp=e-vec2(-.42,.58); c+=in_*vec3(1.)*exp(-dot(sp*vec2(3.,7.),sp*vec2(3.,7.))*1.6)*.5;
  float y=-q.y; if(y>-.15){
    for(int i=0;i<9;i++){ float f=(float(i)-4.)/4.; float len=2.7+1.5*h1(float(i)+ph); float x=f*.86*W*(1.-.10*y)+ (.05+.085*y)*sin(y*1.9-t*1.25+f*2.6+ph); float dx=abs(q.x-x); float fade=ss(len,.2,y)*ss(-.12,.06,y); c+=mix(col,rim,.35)*fade*(.0105/(dx+.013)-.045)*.62*step(dx,.24); }
    for(int i=0;i<3;i++){ float f=float(i)-1.; float x=f*.20+(.06+.09*y)*sin(y*2.5-t*1.4+f*1.7); float ww=.115*ss(2.1,.0,y)*(1.+.35*sin(y*13.+f*2.-t)); float dx=abs(q.x-x); float m=ss(ww+.03,ww-.05,dx)*ss(2.0,.3,y)*ss(-.10,.1,y); c+=mix(col,rim,.55)*m*.30; a+=m*.22; } }
  c+=col*.16*exp(-max(length(q*vec2(1.,.9))-.75,0.)*2.4);
  return vec4(c,clamp(a,0.,1.)); }
vec3 put(vec3 c,vec4 j){ return c*(1.-j.a*.75)+j.rgb; }
vec3 deep(vec2 p,float t){
  vec2 m=uMouse; float y=p.y+.5;
  vec3 c=mix(hex(0x05071f),hex(0x08205a),smoothstep(0.,.5,y)); c=mix(c,hex(0x0b5f9e),smoothstep(.42,.85,y)); c=mix(c,hex(0x2fc3cf),smoothstep(.82,1.12,y));
  vec2 o=vec2(.18*asp,.95)-m*.05; vec2 d=p-o; float an=atan(d.x,-d.y);
  float sh=noise(vec2(an*9.+t*.06,t*.08))*.6+noise(vec2(an*23.-t*.09,4.+t*.1))*.4;
  c+=hex(0x6ff0e6)*smoothstep(.45,.95,sh)*smoothstep(.05,1.,y)*.42;
  float ca=pow(1.-abs(noise(vec2(p.x*9.+t*.3,p.y*26.))-noise(vec2(p.x*8.-t*.25,p.y*22.+4.))),9.); c+=hex(0xaefcf0)*ca*smoothstep(.8,1.05,y)*.3;
  float s=min(1.,asp*.8+.12);
  float w=min(asp/.8,1.);
  if(K>.5){
    c=put(c,jelly(p+m*.012,vec2(.13*asp+.02*sin(t*.2),.30+.02*sin(t*.4)),.026*s,4.,vec3(.18,.36,.85),vec3(.40,.70,1.))*.7);
    c=put(c,jelly(p+m*.02,vec2(.235*asp+.02*sin(t*.17),-.12+.025*sin(t*.33)),.046*s,2.,vec3(.45,.28,.95),vec3(.78,.72,1.)));
    c=put(c,jelly(p+m*.045,vec2(.39*asp+.025*sin(t*.13),mix(.17,.02,tall)+.03*sin(t*.29)),.112*s,1.,vec3(.88,.22,.56),vec3(1.,.66,.74)));
  } else {
    float up=.10*tall;
    c=put(c,jelly(p+m*.012,vec2(-.62*w,.27+.02*sin(t*.16)),.040,1.,vec3(.18,.36,.85),vec3(.40,.70,1.))*.7);
    c=put(c,jelly(p+m*.012,vec2(.02,.35+.02*sin(t*.18+2.)),.030,2.4,vec3(.30,.25,.8),vec3(.6,.6,1.))*.7);
    vec3 n=nm(ip(p+vec2(.0022*sin(p.y*34.+t*1.1),.0022*sin(p.x*22.+t*.9)))); c+=vec3(.20,.55,1.)*(n.b*.26+n.g*.16); c=mix(c,mix(vec3(.72,.92,1.),vec3(1.),smoothstep(-.1,.12,p.y-up)),n.r*.97);
    c=put(c,jelly(p+m*.045,vec2(.34*w+.02*sin(t*.11),.155+up*1.6+.03*sin(t*.2+.6)),.105*s,.3,vec3(.88,.22,.56),vec3(1.,.66,.74)));
    c=put(c,jelly(p+m*.03,vec2(-.40*w,-.10+up+.03*sin(t*.17+3.)),.055*s,3.6,vec3(.95,.45,.20),vec3(1.,.82,.52))*.95);
    c=put(c,jelly(p+m*.035,vec2(.06,-.17+up+.03*sin(t*.19+4.)),.042*s,4.7,vec3(.45,.28,.95),vec3(.78,.72,1.))*.9);
  }
  // the bottom and seaweed
  for(int i=0;i<3;i++){ float fi=float(i); float x=p.x+m.x*(.02+.02*fi); float g=-.47+.018*sin(x*3.+fi*2.)-fi*.012;
    float cell=.11+.035*fi; float k=below(p.y,g);
    for(int j=-1;j<2;j++){ float id=floor(x/cell)+float(j), n=h1(id+fi*41.); float hh=(.05+.17*n*n)*(.65+.3*fi)*step(.35,n); float yy=(p.y-g)/max(hh,.001);
      if(yy>-.2&&yy<1.){ float cx=(id+.5)*cell+(n-.5)*.05+.03*sin(yy*3.+t*.6+n*9.)*yy; float w=.011*(1.-yy)*(1.+.55*sin(yy*26.+n*5.))+.002; k=max(k,smoothstep(aa,-aa,abs(x-cx)-w)); } }
    c=mix(c,mix(hex(0x0b2f63),hex(0x03051a),fi/2.),k); }
  for(int i=0;i<4;i++){ float fi=float(i), sc=9.+fi*5.; vec2 u=(p+m*(.05-.01*fi))*sc; u.y-=t*(.5-.08*fi); u.x+=.25*sin(u.y*1.3+t*.4); vec2 id=floor(u), f=fract(u)-.5; float r=h2(id+fi*13.);
    if(i<2){ float rad=.05+.11*r, l=length(f-(vec2(r,h2(id+2.))-.5)*.5); c+=hex(0xbffcff)*step(.965,r)*(smoothstep(.022,0.,abs(l-rad))*.5+smoothstep(rad,0.,l)*.06); }
    else c+=hex(0x9ffbe8)*step(.6,r)*smoothstep(.07,0.,length(f-(vec2(r,h2(id+2.))-.5)*.7))*(.35+.3*sin(t*2.+r*50.)); }
  return c; }


vec3 scene(vec2 p,vec2 uv){ return deep(p,T); }`;

/* A forest at night and fireflies */
S.woods = LIB1 + `
float trunks(vec2 p,float cell,float seed,float w,float par){ float x=p.x+par; float r=0.;
  for(int k=-1;k<=1;k++){ float i=floor(x/cell)+float(k); float h=h1(i+seed); if(h<.16) continue; float cx=(i+.5+(h1(i*3.1+seed)-.5)*.75)*cell; float lean=(h1(i*7.7+seed)-.5)*.10;
    float ww=w*(.55+.8*h1(i*1.9+seed))*(1.+.10*(n1(p.y*24.+i*9.)-.5)+.9*exp(-(p.y+.46)*11.)-.35*(p.y+.1)); float d=abs(x-cx-lean*(p.y+.3)); r=max(r,ss(ww+.0016,ww-.0016,d));
    for(int b=0;b<4;b++){ float f=float(b); float by=.03+f*.115+.09*h1(i*4.+f+seed); float sd=h1(i+f*5.+seed)<.5?-1.:1.; float bx=(x-cx-lean*(p.y+.3))*sd; float ln=cell*(.42+.5*h1(f+i*6.)); float yy=by+bx*.55+.012*sin(bx*42.+f)-bx*bx*1.1; float th=w*.17*(1.-bx/ln); r=max(r,ss(th+.0016,th-.0010,abs(p.y-yy))*step(0.,bx)*step(bx,ln)); } }
  return r; }
float leaves(vec2 p,float s,float seed,float lim){ float f=fbm(p*s+seed+vec2(sin(T*.35+p.y*3.)*.035,0.)); f=f*.72+ns(p*s*9.+seed)*.28; return ss(-.015,.02,f-lim); }
float grass(vec2 p,float cell,float seed,float base,float ht){ float r=0.; for(int k=-3;k<=3;k++){ float i=floor(p.x/cell)+float(k); float rn=h1(i+seed); float h=ht*(.35+.8*h1(i*2.7+seed)); float y=(p.y-base)/h; if(y<0.||y>1.) continue; float bend=(rn-.5)*cell*5.+sin(T*1.1+i*.35+p.x*4.)*cell*.55; float cx=(i+rn)*cell+bend*y*y; r=max(r,ss(cell*.30*(1.-y)+.0011,cell*.30*(1.-y)-.0006,abs(p.x-cx))); } return max(r,step(p.y,base)); }
vec3 scene(vec2 p,vec2 uv){
  float mx=M.x*.018; vec2 mo=vec2(mix(.048,.33*asp,K),mix(.275+.06*tall,.29,K)); float md=length(p-mo);
  vec3 c=mix(vec3(.17,.42,.36),vec3(.045,.17,.21),ss(-.35,.5,p.y)); c+=vec3(.55,.85,.62)*.48*exp(-md*3.2);
  c=mix(c,vec3(.96,1.,.86)*(.93+.10*fbm(p*14.)),ss(.077,.0735,md)); c+=vec3(.8,1.,.75)*.24*exp(-max(md-.075,0.)*16.);
  float f0=fbm(vec2(p.x*2.2-T*.02,p.y*3.2));
  c=mix(c,vec3(.13,.33,.31),trunks(p,.105,5.,.0085,mx*.4)*.72); c=mix(c,vec3(.36,.62,.50),ss(.35,.9,f0)*.32*ss(.30,-.3,p.y));
  c=mix(c,vec3(.075,.22,.23),trunks(p,.175,23.,.0145,mx)*.88);
  vec3 n=nm(ip(p)); c+=vec3(.6,1.,.6)*n.b*.13; c=mix(c,vec3(.955,1.,.87),n.r*.96);
  float f1_=fbm(vec2(p.x*1.8+T*.028+4.,p.y*4.)); c=mix(c,vec3(.42,.70,.55),ss(.42,.95,f1_)*.52*ss(.16,-.26,p.y));
  vec2 q=p-mo; float an=atan(q.x,-q.y); float ray=ss(.52,.95,ns(vec2(an*11.+T*.03,2.)))*ss(.0,.2,md)*ss(.95,.25,md); c+=vec3(.42,.72,.48)*ray*.20;
  float top=leaves(p+vec2(mx*1.6,0.),4.6,8.,.86-ss(.30,.58,p.y+.07*abs(p.x+.05))*.62); c=mix(c,vec3(.028,.095,.105),top*.96);
  float hx=p.x/(.5*R.x/R.y); float edge=ss(.90,.93,-hx)+ss(mix(.95,.46,K),mix(.975,.60,K),hx); c=mix(c,vec3(.022,.07,.085),trunks(p,.36,41.,.030,mx*2.2)*edge);
  c=mix(c,vec3(.05,.17,.15),grass(p,.012,3.,-.385+.03*f1(p.x*3.),.085)); c=mix(c,vec3(.02,.075,.075),grass(p+vec2(mx*2.,0.),.021,11.,-.475+.05*f1(p.x*2.+4.),.16));
  for(int i=0;i<30;i++){ float f=float(i); float sp=.05+.06*h1(f); vec2 o=vec2((h1(f*1.7)-.5)*R.x/R.y*1.05,-.40+.52*pow(h1(f*2.9),1.5)); o+=vec2(sin(T*sp*4.+f*2.),cos(T*sp*5.3+f))*.045; float d=length(p-o); float bl=pow(.5+.5*sin(T*(.5+h1(f*3.3))+f*4.),2.); float s=.6+.9*h1(f*5.); c+=vec3(1.,.86,.30)*bl*(.0000105*s*s/(d*d+.0000065)*.9+.10*exp(-d*36./s)); }
  c*=1.-.55*pow(length(uv-.5)*1.2,2.6); return c; }`;

window.WALL_SHADERS = Object.fromEntries(Object.entries(S).map(([k, v]) => [k, HEAD + v + TAIL]));
window.WALL_VERTEX = "#version 300 es\nlayout(location=0) in vec2 a; void main(){ gl_Position=vec4(a,0.,1.); }";
})();
