'use strict';
const fs=require('node:fs'),path=require('node:path'),{root,write}=require('./vectors.cjs')
const dir=f=>fs.readdirSync(path.join(root,f)).filter(s=>!s.startsWith('.')).sort((a,b)=>a.localeCompare(b,'en',{numeric:true}))
const has=f=>fs.existsSync(path.join(root,f))
const link=(u,s)=>{if(!has(u))throw Error('Missing '+u);return '<a href="'+u+'" download>'+s+'</a>'}
const logoNames={
 'mark':'Full-color bird','mark-small':'Small bird','tile':'Profile &amp; app icon','file':'Source file',
 'horizontal-navy':'Horizontal · navy','horizontal-white':'Horizontal · white',
 'stacked-navy':'Stacked · navy','stacked-white':'Stacked · white',
 'wordmark-navy':'Wordmark · navy','wordmark-white':'Wordmark · white',
 'mark-navy':'Navy bird','mark-white':'White bird','mono-horizontal-navy':'Horizontal · navy only','mono-horizontal-white':'Horizontal · white only','mono-stacked-navy':'Stacked · navy only','mono-stacked-white':'Stacked · white only'
}
const image=(url,cls,title)=>'<div class="sample '+cls+'"><img alt="'+title+'" src="'+url+'"></div>'
function logo(id){
 const name='finch-'+id,title=logoNames[id],v='vectors/'+name+'.svg',pdf='pdf/'+name+'.pdf'
 const png=dir('png').filter(s=>new RegExp('^'+name+'-[0-9]+[.]png$').test(s))
 let artwork=link(v,'SVG')+(has(pdf)?link(pdf,'PDF'):'')
 let bits=png.map(s=>link('png/'+s,s.slice(name.length+1,-4))).join('')
 let classes=(id.includes('white')?'reverse ':'')+((id.includes('horizontal')||id.includes('wordmark'))?'wide':'')
 return '<article>'+image(v,classes,title)+'<h3>'+title+'</h3><div>'+artwork+'</div><div><span>PNG</span>'+bits+'</div></article>'
}
const cards=[['social','Repository preview'],['open-graph','Link preview'],['designing-finch','Designing Finch'],['square','Square post'],['banner','Profile banner'],['slides','Slide background']]
function marketing([id,title]){
 let stem='finch-'+id,file='marketing/'+stem+'.svg',png=dir('marketing').filter(s=>s.startsWith(stem+'-')&&s.endsWith('.png'))
 return '<article>'+image(file,'card',title)+'<h3>'+title+'</h3><div>'+link(file,'SVG')+'<span>PNG</span>'+png.map(s=>link('marketing/'+s,s.slice(stem.length+1,-4).replace('x',' × '))).join('')+'</div></article>'
}
const sections=[
 ['Logos','Use navy lettering on light backgrounds and white lettering on dark. PNG sizes show width in pixels.',['horizontal-navy','horizontal-white','stacked-navy','stacked-white','wordmark-navy','wordmark-white']],
 ['Icons','Use the simplified bird at 16–32 px. Choose the navy tile for a circular profile crop.',['mark','mark-small','tile','file']],
 ['Monochrome','For single-color printing or artwork on a solid background.',['mark-navy','mark-white','mono-horizontal-navy','mono-horizontal-white','mono-stacked-navy','mono-stacked-white']],
 ['Marketing','Every layout includes an editable vector. PNG sizes show width × height in pixels.',null]
]
const slug=t=>t.toLowerCase()
const row=(title,text,links)=>'<div class="line"><div><h3>'+title+'</h3><p>'+text+'</p></div><div>'+links+'</div></div>'
const vars=JSON.parse(fs.readFileSync(path.join(root,'palette/finch.json'),'utf8'))
const page=`<!doctype html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Finch · Asset catalog</title><link rel="icon" href="web/favicon.svg">
<style>
*{box-sizing:border-box}body{margin:0;color:#11182a;background:white;font:16px/1.48 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif}
main,.inner{width:min(1120px,91%);margin:auto}header{background:#11182a;color:white}header .inner{display:flex;align-items:center;min-height:220px;justify-content:space-between;padding:34px 0;gap:16px}
header img{width:clamp(148px,32%,364px)}header div.links{justify-content:end}h1{font-size:clamp(20px,3vw,38px);margin:0 0 10px;line-height:1.1;letter-spacing:-.045em}
a{color:#145649;display:inline-block;text-decoration:underline;text-underline-offset:3px;text-decoration-color:#aabfb8;padding:6px 0;margin-right:16px;font-weight:580;font-size:15px}
a:hover,a:focus-visible{color:#bb174c;text-decoration-color:currentColor}header a{color:#e5edf7;margin:0 16px 0 0}header a:hover,header a:focus-visible{color:#ff9875}
nav{display:flex;flex-wrap:wrap;gap:4px 14px;padding:14px 0;border-bottom:1px solid #dfe3e9}nav a{color:#11182a;text-decoration:none}
section{padding:42px 0 36px;border-bottom:1px solid #dfe3e9}h2{font-size:30px;letter-spacing:-.035em;margin:0}h3{font-size:18px;letter-spacing:-.02em;margin:14px 0 4px}
p{color:#48546a;margin:4px 0 22px}.items{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));gap:32px 26px}
.sample{height:242px;display:grid;grid-template:minmax(0,1fr) / minmax(0,1fr);place-items:center;background:#f3f5f8;border-radius:9px;overflow:hidden}.reverse{background:#11182a}.sample img{height:76%;max-width:84%;object-fit:contain;display:block;min-height:0}.wide img{width:83%;height:auto}.card img{width:100%;height:100%;object-fit:contain}
article span{font:500 13px Menlo,monospace;color:#49536b;margin-right:12px}a[download]{white-space:nowrap}.line{display:flex;align-items:center;justify-content:space-between;gap:15px;padding:17px 0;border-bottom:1px solid #e2e5ed}.line p,.line h3{margin:0}.line p{max-width:610px;font-size:15px}.line>div+div{max-width:48%}
.swatches{display:flex;flex-wrap:wrap;margin:28px 0;gap:24px}.swatches div{min-width:108px;flex:1}.swatches i{display:block;height:45px;border-radius:6px;margin-bottom:10px;border:1px solid #11182a12}code{font:14px Menlo,monospace}footer{padding:26px 0 58px}
@media(max-width:710px){header .inner,.line{align-items:flex-start;flex-direction:column}header .inner{padding:30px 0}header img{width:200px}.line>div+div{max-width:100%}.items{grid-template-columns:1fr}.sample{height:206px}nav{gap:2px}section{padding:30px 0}}
</style></head><body>
<header><div class="inner"><img src="vectors/finch-horizontal-white.svg" alt="Finch"><div><h1>Asset catalog</h1>${link('Finch-catalog.pdf','Quick guide PDF')}${link('source/Finch-vector.afdesign','Affinity master')}</div></div></header>
<main><nav>${[...sections.map(a=>a[0]),'Platforms','Colors'].map(s=>'<a href="#'+slug(s)+'">'+s+'</a>').join('')}</nav>
${sections.map(([title,desc,ids])=>'<section id="'+slug(title)+'"><h2>'+title+'</h2><p>'+desc+'</p><div class="items">'+(ids?ids.map(logo):cards.map(marketing)).join('')+'</div></section>').join('')}
<section id="platforms"><h2>Platforms</h2>
${row('Git and mdBook','Use the social preview for the repository and the small bird for the book favicon.',link('README.md','Usage notes')+link('marketing/finch-social-1280x640.png','Social preview'))}
${row('Favicons','Choose SVG for scalable artwork or ICO for a single file with five resolutions.',link('web/favicon.svg','SVG')+link('web/favicon.ico','ICO')+[16,24,32,48,64].map(n=>link('web/favicon-'+n+'.png',n+' px')).join(''))}
${row('Home screen','The maskable file has extra space around the bird.',link('web/apple-touch-icon.png','Apple touch')+link('web/icon-192.png','192 px')+link('web/icon-512.png','512 px')+link('web/icon-maskable-512.png','Maskable'))}
${row('Xcode','Use apple/Finch.xcassets for AppIcon, FinchLogo, FinchMark and FinchNavy.',link('apple/Finch.icns','macOS ICNS')+link('apple/Finch.xcassets/AppIcon.appiconset/Finch-iOS-1024.png','iOS PNG'))}
</section>
<section id="colors"><h2>Colors</h2><div class="swatches">${Object.entries(vars).map(([k,v])=>'<div><i style="background:'+v+'"></i><b>'+k+'</b><br><code>'+v+'</code></div>').join('')}</div>${link('palette/Finch.ase','Swatches ASE')}${link('palette/finch.css','CSS')}${link('palette/finch.json','JSON')}</section>
<footer><a href="#top">Back to top ↑</a>${link('source/Finch-vector.svg','Original SVG')}${link('README.md','Export instructions')}</footer></main></body></html>`
write('index.html',page.replace('<body>','<body id="top">'))
