'use strict';
// All lockups use the paths and gradients of the original Affinity trace.
const fs=require('node:fs'), path=require('node:path')
const root=path.resolve(__dirname,'..')
const read=f=>fs.readFileSync(path.join(root,f),'utf8')
const write=(f,s)=>{const target=path.join(root,f);fs.mkdirSync(path.dirname(target),{recursive:true});fs.writeFileSync(target,s)}
const src=read('source/Finch-vector.svg')
const navy='#11182a',white='#ffffff',defs=src.match(/<defs>[\s\S]*?<\/defs>/)[0]
const bird=src.slice(src.indexOf('<g id="Finch">'),src.indexOf('<g id="Wordmark"')).trim()
const type=src.slice(src.indexOf('<g id="Wordmark"'),src.indexOf('</svg>')).trim()
const curves=Object.fromEntries(Array.from(bird.matchAll(/<path id="([^"]+)"[^>]* d="([^"]+)"/g),m=>[m[1],m[2]]))
if(Object.keys(curves).length!==17||!curves.Body.includes('1393.3 825.14')||!curves.Tail.startsWith('M1393.3 825.14 '))throw Error('Check the named curves in the master artwork.')
const n=a=>+a.toFixed(6)
const box={mark:[1002.97,204.35,714.64,785.08],type:[1016.58,1063.71,686.85,217.26],lockup:[1002.97,204.35,714.64,1076.62]}
const outer=curves.Body.slice(0,curves.Body.indexOf('1393.3 825.14'))+curves.Tail.slice(1,curves.Tail.indexOf('1172.02 899.55'))+curves.Body.slice(curves.Body.indexOf('1172.02 899.55'))
const solid=color=>'<g id="Finch" fill="'+color+'"><path id="Wing" d="'+curves['Far-wing']+'"/><path id="Silhouette" d="'+outer+'"/></g>'
const letters=(color=navy)=>type.replace('#ffffff',color)
function place(s,b,cx,cy,size,byWidth=false){
 const [x,y,w,h]=b,scale=size/(byWidth?w:h)
 return '<g transform="translate('+n(cx)+' '+n(cy)+') scale('+n(scale)+') translate('+n(-x-w/2)+' '+n(-y-h/2)+')">'+s+'</g>'
}
const mark=(cx,cy,height,color)=>place(color?solid(color):bird,box.mark,cx,cy,height)
const word=(cx,cy,width,color)=>place(letters(color),box.type,cx,cy,width,true)
const stack=(cx,cy,height,color,mono=false)=>place((mono?solid(color):bird)+'\n'+letters(color),box.lockup,cx,cy,height)
const horizontal=(cx,cy,width,color,mono=false)=>'<g transform="translate('+n(cx-width/2)+' '+n(cy-width/6)+') scale('+n(width/1200)+')">'+mark(194.6,200,358,mono?color:undefined)+word(789,200,758,color)+'</g>'
const rect=(w,h,c=navy)=>'<rect width="'+w+'" height="'+h+'" fill="'+c+'"/>'
function svg(w,h,body,title='Finch',extra=''){
 let used=body.includes('url(#g-')?defs:''
 return ['<?xml version="1.0" encoding="UTF-8"?>','<svg xmlns="http://www.w3.org/2000/svg" width="'+w+'" height="'+h+'" viewBox="0 0 '+w+' '+h+'" role="img" aria-label="'+title+'">','<title>'+title+'</title>',used,extra,body,'</svg>',''].join('\n')
}
// At small sizes, open the gap behind the head and keep only two ribbon accents.
function micro(color){
 const wing='M91 6 C104 38 129 56 145 73 C153 82 152 92 158 101 L151 107 C131 85 120 79 87 66 Q81 54 83 39 L99 53 Q82 23 91 6Z'
 const body='M18 22 C44 44 77 61 107 73 C134 85 131 111 162 118 L155 111 C168 101 172 89 190 89 Q204 89 212 100 L225 108 Q201 114 197 134 C189 173 165 182 123 188 Q93 190 70 232 Q64 215 68 205 Q44 217 15 216 Q72 181 94 154 Q110 156 122 147 Q91 155 68 137 L84 131 Q53 131 37 106 L61 108 Q29 97 18 67 L49 78 Q17 57 18 22Z'
 const inside='<path fill="#0cab79" d="M61 50 C132 86 109 137 159 128 C119 153 113 111 75 89 L98 96 Q91 74 61 50Z"/><path fill="#0ba777" d="M68 205 C105 161 141 188 170 138 Q162 180 123 188 Q93 190 70 232 Q64 215 68 205Z"/>'
 const grad='<defs><linearGradient id="small" gradientUnits="userSpaceOnUse" x1="105" y1="36" x2="134" y2="198"><stop stop-color="#ff6635"/><stop offset="0.48" stop-color="#ef4143"/><stop offset="1" stop-color="#d82168"/></linearGradient></defs>'
 return (color?'':grad)+'<g fill="'+(color||'url(#small)')+'"><path d="'+wing+'"/><path d="'+body+'"/>'+(color?'':inside)+'</g>'
}
const small=(cx,cy,height,color)=>place(micro(color),[15,6,210,226],cx,cy,height)
function build(){
 function out(id,w,h,body,title){write('vectors/finch-'+id+'.svg',svg(w,h,body,title))}
 out('mark',1024,1024,mark(512,512,964),'Finch bird')
 out('tile',1024,1024,rect(1024,1024)+mark(512,512,739),'Finch app icon')
 out('mark-small',240,240,small(120,120,226),'Finch small icon')
 for(let [name,c] of [['white',white],['navy',navy]]){
  out('horizontal-'+name,1200,400,horizontal(600,200,1200,c),'Finch')
  out('stacked-'+name,900,1200,stack(450,600,1100,c),'Finch')
  out('wordmark-'+name,900,300,word(450,150,852,c),'Finch')
  out('mark-'+name,1024,1024,mark(512,512,964,c),'Finch bird')
  out('mono-horizontal-'+name,1200,400,horizontal(600,200,1200,c,true),'Finch')
  out('mono-stacked-'+name,900,1200,stack(450,600,1100,c,true),'Finch')
 }
 out('file',256,256,'<path fill="'+navy+'" d="M54 7H150L211 68V234Q211 249 196 249H54Q39 249 39 234V22Q39 7 54 7Z"/><path fill="#384561" d="M150 7V54Q150 68 164 68H211Z"/>'+small(125,153,142),'Finch source file')
}
if(require.main===module)build()
module.exports={build,read,write,root,src,navy,white,bird,defs,box,mark,word,stack,horizontal,rect,svg,small,solid}
