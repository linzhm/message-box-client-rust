import express from 'express'
import { PrivateKey, ProtoWallet } from '@bsv/sdk'
import { createAuthMiddleware } from '@reference/auth'
import { createInteropDatabase } from './test_database'
import { bindMessageBoxRuntime } from '@reference/runtime'
import { postAuth } from '@reference/routes'
const main = async () => {
const db = await createInteropDatabase()
const wallet=new ProtoWallet(PrivateKey.fromRandom());bindMessageBoxRuntime({knex:db,wallet})
const app=express();app.use(express.json({limit:'5mb'}));app.use(createAuthMiddleware({wallet,allowUnauthenticated:false,logLevel:'error'}))
for(const route of postAuth) (app as any)[route.type](route.path,route.func)
app.listen(5002,'127.0.0.1',()=>console.log('READY real pinned routes + real BRC103/104 + in-memory SQLite on 127.0.0.1:5002'))
}
main().catch(e=>{console.error(e);process.exitCode=1})
