import knexFactory from 'knex'

export async function createInteropDatabase() {
  const db = knexFactory({
    client: 'better-sqlite3',
    connection: { filename: ':memory:' },
    useNullAsDefault: true,
    pool: { min: 1, max: 1 },
    postProcessResponse(result) {
      const convert = (row: any) => {
        if (row == null || typeof row !== 'object') return row
        for (const key of ['created_at', 'updated_at', 'last_used', 'createdAt', 'updatedAt', 'lastUsed']) {
          if (row[key] != null) row[key] = new Date(row[key])
        }
        return row
      }
      return Array.isArray(result) ? result.map(convert) : convert(result)
    },
  })
  await db.schema.createTable('messageBox', table => {
    table.increments('messageBoxId')
    table.timestamps(true, true)
    table.string('type').notNullable()
    table.string('identityKey').notNullable()
    table.unique(['type', 'identityKey'])
  })
  await db.schema.createTable('messages', table => {
    table.string('messageId').primary()
    table.timestamps(true, true)
    table.integer('messageBoxId').notNullable()
    table.string('sender').notNullable()
    table.string('recipient').notNullable()
    table.text('body').notNullable()
    table.timestamp('expires_at').nullable()
  })
  await db.schema.createTable('message_permissions', table => {
    table.increments('id')
    table.timestamps(true, true)
    table.string('recipient').notNullable()
    table.string('sender').nullable()
    table.string('sender_scope').notNullable().defaultTo('')
    table.string('message_box').notNullable()
    table.integer('recipient_fee').notNullable()
    table.unique(['recipient', 'message_box', 'sender_scope'])
  })
  await db.schema.createTable('server_fees', table => {
    table.increments('id')
    table.timestamps(true, true)
    table.string('message_box').unique()
    table.integer('delivery_fee')
  })
  await db.schema.createTable('message_resource_locks', table => {
    table.string('identity_key').primary()
    table.timestamp('updated_at').notNullable()
  })
  await db.schema.createTable('device_registrations', table => {
    table.increments('id')
    table.timestamps(true, true)
    table.string('identity_key').notNullable()
    table.string('fcm_token').unique()
    table.string('device_id').nullable()
    table.string('platform').nullable()
    table.timestamp('last_used').nullable()
    table.boolean('active').defaultTo(true)
  })
  return db
}
