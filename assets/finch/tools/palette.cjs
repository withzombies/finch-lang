'use strict';
const {write}=require('./vectors.cjs')
const colors={Ink:'#11182A',Tangerine:'#FE8244',Coral:'#FF522E',Berry:'#D82168',Jade:'#10B07A',Pine:'#08866A',White:'#FFFFFF'}
const swatches=Object.entries(colors)
write('palette/finch.json',JSON.stringify(colors,null,2)+'\n')
write('palette/finch.css',':root {\n'+swatches.map(([name,color])=>'  --finch-'+name.toLowerCase()+': '+color+';').join('\n')+'\n}\n')
const field=(bytes,n)=>{let b=Buffer.alloc(bytes);b.writeUIntBE(n,0,bytes);return b}
const rgb=hex=>Buffer.from(hex.slice(1),'hex')
const parts=[Buffer.from('ASEF'),field(2,1),field(2,0),field(4,swatches.length)]
for(let [name,hex] of swatches){
 const label=Buffer.from(name+'\0','utf16le').swap16()
 const channels=Buffer.alloc(12)
 rgb(hex).forEach((v,i)=>channels.writeFloatBE(v/255,4*i))
 const block=Buffer.concat([field(2,label.length/2),label,Buffer.from('RGB '),channels,field(2,2)])
 parts.push(field(2,1),field(4,block.length),block)
}
write('palette/Finch.ase',Buffer.concat(parts))
