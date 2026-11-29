// ui-sdk base styles first, so the app stylesheet wins over them.
import '@ui-sdk/core/web.css'
import './components'

import './style.css'
import './agent'
import { shellMarkup } from './template'
import { init } from './app'

document.getElementById('app')!.innerHTML = shellMarkup()
void init()
