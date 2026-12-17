#!/usr/bin/env node
'use strict';
// Rebuild all public exports from the named paths in source/Finch-vector.svg.
const fs=require('node:fs'),path=require('node:path'),{execFileSync:run}=require('node:child_process')
const {build,read,write,root,navy,white,mark,word,stack,horizontal,rect,svg,small,solid}=require('./vectors.cjs')
const labels=require('./labels.json')
const cmd=(c,a,input)=>run(c,a,{input,maxBuffer:96*1024*1024})
const fit=(name,x,y,w,fill)=>'<path transform="translate('+x+' '+y+') scale('+(w/labels[name].width).toFixed(7)+')" fill="'+fill+'" d="'+labels[name].d+'"/>'
function raster(source,w,h,filename,opaque=false){
 const m=w<=128?6:w<=540?3:w<=1800?2:1
 const px=cmd('rsvg-convert',['-w',String(w*m),'-h',String(h*m)],source)
 let args=['png:-']
 if(m>1)args.push('-filter','Mitchell','-resize',w+'x'+h+'!')
 if(opaque)args.push('-background',navy,'-alpha','remove','-alpha','off')
 args.push('-depth','8','-strip','-define','png:exclude-chunk=date,time','-define','png:compression-level=9',(opaque?'PNG24:':'PNG32:')+'-')
 const png=cmd('magick',args,px)
 if(png.readUInt32BE(16)!==w||png.readUInt32BE(20)!==h||png[25]!== (opaque?2:6))throw Error(filename)
 write(filename,png)
}
function pdf(source,name){write(name,cmd('rsvg-convert',['-f','pdf'],source))}
function trajectories(w,h,light=false){
 const c=light?'#334361':'#8ba6cf'
 let lines=[]
 for(let i=0;i<20;i++){
  const f=i/19,y=548+f*145
  lines.push('<path d="M-65 '+y+' C508 '+(673+f*172)+' 836 '+(557+f*160)+' 1053 '+(268+f*134)+' S1322 '+(53+f*150)+' 1454 '+(79+f*131)+'" opacity="'+(.046+.099*f).toFixed(3)+'"/>')
 }
 return '<g transform="scale('+(w/1280)+' '+(h/640)+')" stroke="'+c+'" stroke-width="1.1" fill="none">'+lines.join('')+'</g>'
}
function social(w,h){
 const k=w/1280,center=h/2
 const body=rect(w,h)+trajectories(w,h)+'<g transform="translate(0 '+center+') scale('+k+')">'+
 word(370,-35,530,white)+fit('descriptor',106,96,513,'#cbd5e7')+mark(966,0,478)+'</g>'
 return svg(w,h,body,'Finch — A language for native applications')
}
function marketing(){
 const items=[
  ['social',1280,640,social(1280,640)],
  ['open-graph',1200,630,social(1200,630)],
  ['square',1080,1080,svg(1080,1080,rect(1080,1080)+stack(540,540,832,white),'Finch')],
  ['banner',1500,500,svg(1500,500,rect(1500,500)+trajectories(1500,500)+horizontal(803,248,965,white),'Finch')],
  ['designing-finch',1280,640,svg(1280,640,rect(1280,640,'#f6f6f2')+trajectories(1280,640,true)+fit('book',105,169,327,navy)+word(369,373,534,navy)+mark(966,320,478),'Designing Finch')],
  ['slides',1920,1080,read('source/Finch-vector.svg')]
 ]
 for(let [key,w,h,s] of items){
  const stem='marketing/finch-'+key
  write(stem+'.svg',s)
  raster(s,w,h,stem+'-'+w+'x'+h+'.png',true)
  if(key==='slides')raster(s,3840,2160,stem+'-3840x2160.png',true)
 }
}
function web(){
 const simple=svg(240,240,small(120,120,226),'Finch')
 const mask=svg(1024,1024,rect(1024,1024)+mark(512,512,614),'Finch')
 write('web/favicon.svg',simple)
 const sizes=[16,24,32,48,64]
 for(const w of sizes)raster(w<48?simple:read('vectors/finch-mark.svg'),w,w,'web/favicon-'+w+'.png')
 // The ICO directory points to the same PNG frames as the standalone icons.
 const frames=sizes.map(w=>fs.readFileSync(path.join(root,'web/favicon-'+w+'.png')))
 const dir=Buffer.alloc(6+16*frames.length)
 dir.writeUInt16LE(1,2);dir.writeUInt16LE(frames.length,4)
 let offset=dir.length
 frames.forEach((png,i)=>{
  let b=6+16*i;dir[b]=dir[b+1]=sizes[i];dir.writeUInt16LE(1,b+4);dir.writeUInt16LE(32,b+6)
  dir.writeUInt32LE(png.length,b+8);dir.writeUInt32LE(offset,b+12);offset+=png.length
 })
 write('web/favicon.ico',Buffer.concat([dir,...frames]))
 raster(read('vectors/finch-tile.svg'),180,180,'web/apple-touch-icon.png',true)
 for(const w of [192,512])raster(read('vectors/finch-tile.svg'),w,w,'web/icon-'+w+'.png',true)
 raster(mask,512,512,'web/icon-maskable-512.png',true)
 const icons=[192,512].map(w=>({src:'icon-'+w+'.png',type:'image/png',sizes:w+'x'+w,purpose:'any'}))
 icons.push({src:'icon-maskable-512.png',type:'image/png',sizes:'512x512',purpose:'maskable'})
 write('web/site.webmanifest',JSON.stringify({name:'Finch',short_name:'Finch',theme_color:navy,background_color:navy,icons},null,2)+'\n')
 write('web/icons.html','<link rel="icon" href="./favicon.ico" sizes="any">\n<link rel="icon" href="./favicon.svg" type="image/svg+xml">\n<link rel="apple-touch-icon" href="./apple-touch-icon.png">\n<link rel="manifest" href="./site.webmanifest">\n<meta name="theme-color" content="#11182a">\n')
}
function exportsFor(key,widths,ratio=1,exportPdf=false){
 const s=read('vectors/finch-'+key+'.svg')
 for(let w of widths)raster(s,w,Math.round(w/ratio),'png/finch-'+key+'-'+w+'.png',key==='tile')
 if(exportPdf)pdf(s,'pdf/finch-'+key+'.pdf')
}
function png(){
 exportsFor('mark',[48,64,96,128,192,256,512,1024,2048,4096],1,true)
 exportsFor('mark-small',[16,24,32,48])
 exportsFor('tile',[128,256,512,1024,2048])
 exportsFor('file',[32,64,128,256,512])
 for(const c of ['navy','white']){
  exportsFor('horizontal-'+c,[384,768,1536,3072],3,true)
  exportsFor('stacked-'+c,[384,768,1536],.75,true)
  exportsFor('wordmark-'+c,[384,768,1536],3,true)
  exportsFor('mark-'+c,[128,512,2048],1,true)
  exportsFor('mono-horizontal-'+c,[768,1536],3,true)
  exportsFor('mono-stacked-'+c,[768,1536],.75,true)
 }
}
if(require.main===module){build();web();marketing();png()}
module.exports={raster,web,marketing,png}
