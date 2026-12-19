<template>
  <n-space vertical size="large">
    <div class="provider-header">
      <n-text strong style="font-size: 16px">供应商管理</n-text>
      <n-button type="primary" size="small" @click="openCreateModal">
        添加供应商
      </n-button>
    </div>

    <n-spin :show="loading">
      <div ref="gridRef" class="provider-grid-wrap">
        <div
          v-for="section in providerSections"
          v-show="section.items.length > 0"
          :key="section.key"
          class="provider-section"
          :data-kind="section.key"
        >
          <div class="provider-section-header">
            <n-text strong class="provider-section-title">{{ section.title }}</n-text>
            <n-tag size="small" :bordered="false" round>{{ section.items.length }}</n-tag>
          </div>
          <TransitionGroup
            name="provider-reorder"
            tag="div"
            class="provider-grid"
            :data-kind="section.key"
          >
            <div
              v-for="p in section.items"
              :key="p.id"
              class="provider-card"
              :class="{
                'provider-card--disabled': !p.enabled,
                'provider-card--codex': isCodexProvider(p),
                'provider-card--dragging': drag.active && drag.id === p.id,
                'provider-card--placeholder': drag.active && drag.id === p.id,
              }"
              :data-format="p.format"
              :data-provider-id="p.id"
            >
              <div class="provider-card-bar" />
              <div
                class="provider-card-header"
                @pointerdown="onCardPointerDown($event, p.id, section.key)"
              >
                <span
                  class="provider-drag-handle"
                  title="拖动排序"
                  @pointerdown.stop="onCardPointerDown($event, p.id, section.key)"
                >
                  <span class="provider-drag-grip" aria-hidden="true" />
                </span>
                <div class="provider-card-title">
                  <span class="provider-card-name" :title="p.name">{{ p.name }}</span>
                  <div class="provider-card-badges">
                    <n-tag
                      v-if="isCodexProvider(p)"
                      size="small"
                      type="success"
                      round
                    >
                      Codex 官方
                    </n-tag>
                    <n-tag
                      v-for="f in providerFormats(p)"
                      :key="f"
                      size="small"
                      :type="formatColorMap[f] || 'default'"
                      round
                    >
                      {{ f }}
                    </n-tag>
                  </div>
                </div>
                <n-switch :value="p.enabled" size="small" @update:value="(v: boolean) => handleToggle(p.id, v)" />
              </div>

              <n-text depth="3" class="provider-card-url font-mono" :title="p.base_url">{{ p.base_url }}</n-text>

              <div v-if="isCodexProvider(p)" class="codex-account-panel">
                <div class="codex-panel-label">账号</div>
                <template v-if="p.codex_account && p.codex_account.status !== 'missing'">
                  <div class="codex-account-main">
                    <n-tooltip
                      v-if="p.codex_account.last_error"
                      trigger="hover"
                      placement="top"
                      style="max-width: 360px"
                    >
                      <template #trigger>
                        <n-tag size="small" :bordered="false" :type="codexStatusType(p.codex_account.status)">
                          {{ codexStatusText(p.codex_account) }}
                        </n-tag>
                      </template>
                      {{ p.codex_account.last_error }}
                    </n-tooltip>
                    <n-tag
                      v-else
                      size="small"
                      :bordered="false"
                      :type="codexStatusType(p.codex_account.status)"
                    >
                      {{ codexStatusText(p.codex_account) }}
                    </n-tag>
                    <span class="codex-account-email">{{ p.codex_account.email || p.codex_account.chatgpt_account_id || '未知账号' }}</span>
                    <span v-if="p.codex_account.plan_type" class="codex-account-plan">{{ p.codex_account.plan_type }}</span>
                  </div>
                  <div v-if="p.codex_account.last_error" class="codex-account-error">
                    {{ p.codex_account.last_error }}
                  </div>
                  <div v-if="p.codex_account.expires_at" class="codex-account-expiry">
                    Access 预计 {{ formatExpiry(p.codex_account.expires_at) }}
                    <n-text depth="3" style="font-size: 11px">（过点仍可自动续期，除非登录失效）</n-text>
                  </div>
                  <div v-if="p.codex_account.last_refresh_at" class="codex-account-expiry">
                    上次刷新 {{ formatExpiry(p.codex_account.last_refresh_at) }}
                  </div>
                </template>
                <template v-else>
                  <div class="codex-account-main">
                    <n-tag size="small" :bordered="false" type="warning">未登录</n-tag>
                    <span class="codex-account-email">尚未绑定 Codex 账号，请先登录</span>
                  </div>
                </template>
              </div>

              <div v-if="isCodexProvider(p) && p.codex_account?.status === 'active'" class="codex-usage">
                <div class="codex-panel-label">额度</div>
                <div v-if="usageLoading[p.id] && !usageByProvider[p.id]" class="codex-usage-loading">额度加载中…</div>
                <n-text v-else-if="usageErrorByProvider[p.id]" depth="3" style="font-size: 12px">
                  {{ usageErrorByProvider[p.id] }}
                </n-text>
                <template v-else-if="usageByProvider[p.id]">
                  <n-text v-if="!usageByProvider[p.id]!.allowed" type="error" style="font-size: 12px">
                    账号当前不可用（额度拦截）
                  </n-text>
                  <div
                    v-for="w in usageByProvider[p.id]!.windows"
                    :key="w.limit_window_seconds"
                    class="codex-usage-row"
                  >
                    <div class="codex-usage-meta">
                      <span class="codex-usage-label">{{ w.label }}</span>
                      <span class="codex-usage-pct">剩余 {{ formatPercent(w.remaining_percent) }}% · 已用 {{ formatPercent(w.used_percent) }}%</span>
                    </div>
                    <n-progress
                      type="line"
                      :percentage="Math.min(100, Math.max(0, Math.round(w.remaining_percent)))"
                      :status="usageProgressStatus(usageByProvider[p.id]!, w)"
                      :show-indicator="false"
                      :height="8"
                    />
                    <n-text depth="3" class="codex-usage-reset" :title="w.reset_at ? formatExpiry(w.reset_at) : undefined">
                      {{ formatResetText(w) }}
                    </n-text>
                  </div>
                </template>
              </div>

              <div class="provider-card-models">
                <div class="codex-panel-label">模型</div>
                <div class="provider-card-models-list">
                  <template v-if="p.models.length">
                    <n-tag
                      v-for="m in p.models"
                      :key="m.model_name"
                      size="small"
                      round
                      :bordered="false"
                      type="default"
                      class="provider-model-tag"
                    >
                      {{ m.model_name }}
                    </n-tag>
                  </template>
                  <n-text v-else depth="3" style="font-size: 12px">暂无模型</n-text>
                </div>
              </div>

              <div class="provider-card-actions">
                <template v-if="isCodexProvider(p)">
                  <n-button
                    size="tiny"
                    type="primary"
                    :disabled="p.codex_account?.status !== 'active'"
                    :loading="applyingLocal === p.id"
                    @click="confirmApplyLocal(p)"
                  >
                    应用
                  </n-button>
                  <n-button
                    quaternary
                    size="tiny"
                    type="success"
                    @click="beginCodexLogin(p.id)"
                  >
                    {{ p.codex_account && p.codex_account.status !== 'missing' ? '重新登录' : '登录' }}
                  </n-button>
                  <n-button
                    quaternary
                    size="tiny"
                    type="warning"
                    :loading="refreshingToken === p.id"
                    @click="handleRefreshCodexToken(p.id)"
                  >
                    刷新令牌
                  </n-button>
                  <n-button
                    v-if="p.codex_account?.status === 'active'"
                    quaternary
                    size="tiny"
                    :loading="usageLoading[p.id]"
                    @click="fetchCodexUsage(p.id, true)"
                  >
                    刷新额度
                  </n-button>
                </template>
                <n-button quaternary size="tiny" type="info" @click="openTestModal(p)">
                  测试
                </n-button>
                <n-button quaternary size="tiny" type="primary" @click="openEditModal(p)">
                  编辑
                </n-button>
                <n-popconfirm @positive-click="handleDelete(p)">
                  <template #trigger>
                    <n-button quaternary size="tiny" type="error">删除</n-button>
                  </template>
                  {{ deleteConfirmText(p) }}
                </n-popconfirm>
              </div>
            </div>
          </TransitionGroup>
        </div>
      </div>

      <div
        v-if="drag.active && dragGhost"
        class="provider-drag-ghost"
        :style="dragGhostStyle"
      >
        <div class="provider-card provider-card--ghost" :data-format="dragGhost.format">
          <div class="provider-card-bar" />
          <div class="provider-card-header">
            <span class="provider-drag-handle">
              <span class="provider-drag-grip" aria-hidden="true" />
            </span>
            <div class="provider-card-title">
              <span class="provider-card-name">{{ dragGhost.name }}</span>
            </div>
          </div>
          <n-text depth="3" class="provider-card-url font-mono">{{ dragGhost.base_url }}</n-text>
        </div>
      </div>

      <n-empty v-if="!loading && providers.length === 0" description="暂无供应商" style="padding: 48px 0" />
    </n-spin>

    <n-modal
      v-model:show="showModal"
      preset="dialog"
      :title="isEditing ? '编辑供应商' : '添加供应商'"
      positive-text="确认"
      negative-text="取消"
      :loading="modalLoading"
      @positive-click="handleSubmit"
      style="width: 680px"
    >
      <n-form :model="form" label-placement="left" label-width="80">
        <n-form-item label="渠道类型" required>
          <n-select
            v-model:value="form.provider_kind"
            :options="kindOptions"
            :disabled="isEditing"
            style="width: 260px"
          />
        </n-form-item>
        <n-form-item label="名称" required>
          <n-input v-model:value="form.name" placeholder="例如: opencode" :input-props="{ autocapitalize: 'off' }" />
          <template #feedback>
            <n-text v-if="form.name && !/^[A-Za-z][A-Za-z0-9_-]*$/.test(form.name)" type="error" style="font-size: 12px">
              仅支持英文字母、数字、- 与 _，必须以字母开头
            </n-text>
          </template>
        </n-form-item>
        <template v-if="isCodexForm">
          <n-form-item label="账号">
            <n-space vertical size="small" style="width: 100%">
              <n-alert type="info" :bordered="false">
                创建后可登录 ChatGPT 授权（与官方 Codex CLI 相同的 OAuth 流程）；登录弹窗中也可导入本机 ~/.codex 凭证或直接粘贴凭证 JSON。
              </n-alert>
              <div v-if="isEditing && editingCodexAccount" class="codex-edit-account">
                <n-tag size="small" :type="codexStatusType(editingCodexAccount.status)" :bordered="false">
                  {{ codexStatusText(editingCodexAccount) }}
                </n-tag>
                <span>{{ editingCodexAccount.email || editingCodexAccount.chatgpt_account_id || '未知账号' }}</span>
                <span v-if="editingCodexAccount.plan_type" class="codex-account-plan">{{ editingCodexAccount.plan_type }}</span>
              </div>
              <div v-if="isEditing" style="display: flex; gap: 8px">
                <n-button size="small" type="success" secondary @click="beginCodexLogin(editingId)">
                  重新登录 / 更换账号
                </n-button>
                <n-button size="small" secondary @click="showPasteJson = !showPasteJson">
                  粘贴凭证 JSON
                </n-button>
                <n-button
                  size="small"
                  secondary
                  :loading="echoingJson"
                  @click="handleShowCredentialJson(editingId)"
                >
                  查看凭证 JSON
                </n-button>
              </div>
              <div v-if="isEditing && showPasteJson" class="codex-paste-box">
                <n-input
                  v-model:value="pasteJsonText"
                  type="textarea"
                  :rows="6"
                  placeholder='粘贴完整 auth.json 或其 tokens 对象：{"id_token":"…","access_token":"…","refresh_token":"…","account_id":"…"}'
                  :input-props="{ autocapitalize: 'off', spellcheck: false }"
                  class="font-mono"
                />
                <div style="display: flex; justify-content: space-between; align-items: center; margin-top: 6px">
                  <n-text depth="3" style="font-size: 12px">
                    需包含 id_token / access_token / refresh_token；若凭证同时被其他客户端使用，任一侧刷新会使本渠道失效。
                  </n-text>
                  <n-button
                    size="small"
                    type="primary"
                    :loading="pastingJson"
                    @click="handleImportCredentialJson(editingId)"
                  >
                    绑定凭证
                  </n-button>
                </div>
              </div>
            </n-space>
          </n-form-item>
        </template>
        <template v-else>
        <n-form-item label="Base URL" required>
          <n-input v-model:value="form.base_url" placeholder="例如: https://api.openai.com（末尾含 /v1 也可以，自动去重）" :input-props="{ autocapitalize: 'off' }" />
        </n-form-item>
        <n-form-item label="上游协议" required>
          <div class="protocol-list">
            <div v-for="(proto, index) in form.protocols" :key="index" class="protocol-row">
              <div class="protocol-row-main">
                <n-radio
                  :checked="proto.is_primary"
                  @update:checked="() => setPrimaryProtocol(index)"
                >
                  默认
                </n-radio>
                <n-select
                  v-model:value="proto.format"
                  :options="formatOptions"
                  style="width: 170px"
                />
                <n-input
                  v-model:value="proto.base_url"
                  placeholder="Base URL 覆盖，留空用默认"
                  :input-props="{ autocapitalize: 'off' }"
                  style="flex: 1"
                />
                <n-button
                  quaternary
                  type="error"
                  size="small"
                  :disabled="form.protocols.length <= 1"
                  @click="removeProtocol(index)"
                >
                  删除
                </n-button>
              </div>
              <n-input
                v-model:value="proto.endpoint_path"
                size="small"
                :placeholder="endpointPlaceholder(proto.format)"
                :input-props="{ autocapitalize: 'off' }"
              />
            </div>
            <n-button
              dashed
              size="small"
              :disabled="form.protocols.length >= formatOptions.length"
              @click="addProtocol"
            >
              + 添加协议
            </n-button>
            <n-text depth="3" style="font-size: 12px">
              下游请求协议与某条协议匹配时直接透传（不转换）；默认协议用于不匹配时的格式转换。
            </n-text>
          </div>
        </n-form-item>
        <n-form-item label="上游 User-Agent">
          <n-input-group>
            <n-input
              v-model:value="form.upstream_user_agent"
              placeholder="留空则用全局 UA"
              :input-props="{ autocapitalize: 'off' }"
            />
            <n-button @click="form.upstream_user_agent = CLAUDE_CLI_UA">
              Claude CLI
            </n-button>
          </n-input-group>
        </n-form-item>
        <n-form-item label="API Key" :required="!isEditing">
          <n-input
            v-model:value="form.api_key"
            type="password"
            show-password-on="click"
            :placeholder="isEditing ? '留空则不修改' : '输入 API Key'"
          />
        </n-form-item>
        </template>

        <n-divider>模型列表</n-divider>

        <n-space vertical size="small">
          <div v-if="isCodexForm" style="margin-bottom: 4px">
            <n-button
              v-if="isEditing && editingCodexAccount?.status === 'active'"
              dashed
              size="small"
              :loading="refreshingOfficialModels"
              @click="handleRefreshOfficialModels"
            >
              刷新官方模型
            </n-button>
            <n-button v-else dashed size="small" @click="applyCodexPresetModels">
              填入官方预设模型
            </n-button>
          </div>
          <div
            v-for="(_, index) in form.models"
            :key="index"
            style="display: flex; align-items: center; gap: 8px"
          >
            <n-input
              v-model:value="form.models[index].model_name"
              placeholder="模型名称"
              style="flex: 1"
            />
            <n-input-number
              v-model:value="form.models[index].context_window"
              placeholder="上下文窗口"
              :min="1000"
              :step="1000"
              style="width: 160px"
            >
              <template #suffix>tokens</template>
            </n-input-number>
            <n-button
              quaternary
              size="small"
              :type="hasNonPermissiveCaps(index) ? 'warning' : 'default'"
              @click="openCapModal(index)"
            >
              能力
            </n-button>
            <n-button
              quaternary
              type="error"
              size="small"
              @click="removeModel(index)"
            >
              删除
            </n-button>
          </div>
          <div style="display: flex; gap: 8px">
            <n-button dashed size="small" @click="addModel">
              + 添加模型
            </n-button>
            <n-button v-if="!isCodexForm" dashed size="small" :loading="probing" @click="handleProbeModels">
              探测模型
            </n-button>
          </div>
        </n-space>
      </n-form>
    </n-modal>

    <n-modal
      v-model:show="showProbeModal"
      preset="card"
      title="导入探测到的模型"
      style="width: 560px"
    >
      <n-space vertical>
        <n-text depth="3" style="font-size: 13px">
          共探测到 {{ probeResults.length }} 个模型<span v-if="probeExistingCount > 0">，其中 {{ probeExistingCount }} 个已存在（灰显）</span>，请选择要导入的模型：
        </n-text>
        <n-select
          v-model:value="probeSelected"
          multiple
          filterable
          clearable
          :options="probeOptions"
          placeholder="搜索或选择要导入的模型"
          :max-tag-count="8"
        />
      </n-space>
      <template #footer>
        <div style="display: flex; justify-content: flex-end; gap: 8px">
          <n-button size="small" @click="showProbeModal = false">取消</n-button>
          <n-button size="small" @click="probeSelected = probeOptions.filter((o) => !o.disabled).map((o) => o.value)">全选</n-button>
          <n-button size="small" type="primary" :disabled="probeSelected.length === 0" @click="confirmProbeImport">
            导入（{{ probeSelected.length }}）
          </n-button>
        </div>
      </template>
    </n-modal>

    <n-modal
      v-model:show="showCapModal"
      preset="card"
      title="模型能力 — Failover 参数兼容"
      style="width: 560px"
    >
      <n-space vertical>
        <n-alert type="info" :bordered="false">
          关闭某项能力后，轮换到该模型时会自动剥离对应参数，避免上游 4xx。
          默认全开（与历史行为一致）。
        </n-alert>
        <template v-if="capEditingIndex !== null && form.models[capEditingIndex]">
          <div style="display: grid; grid-template-columns: 1fr 1fr; gap: 8px 24px; margin-top: 8px">
            <div
              v-for="cap in CAP_TOGGLES"
              :key="cap.key"
              style="display: flex; align-items: center; justify-content: space-between"
            >
              <span style="font-size: 13px">{{ cap.label }}</span>
              <n-switch
                :value="!!form.models[capEditingIndex].capabilities[cap.key]"
                @update:value="(v: boolean | string) => (form.models[capEditingIndex!].capabilities[cap.key] = !!v as never)"
              />
            </div>
          </div>
          <n-divider style="margin: 12px 0" />
          <div style="display: flex; align-items: center; gap: 12px">
            <span style="font-size: 13px; min-width: 140px">max_tokens 上限</span>
            <n-input-number
              v-model:value="form.models[capEditingIndex].capabilities.max_output_tokens"
              placeholder="不限"
              :min="1"
              :step="1024"
              style="flex: 1"
              clearable
            >
              <template #suffix>tokens</template>
            </n-input-number>
          </div>
          <div style="display: flex; justify-content: flex-end; gap: 8px; margin-top: 16px">
            <n-button size="small" @click="resetCaps(capEditingIndex)">恢复默认</n-button>
            <n-button size="small" type="primary" @click="showCapModal = false">完成</n-button>
          </div>
        </template>
      </n-space>
    </n-modal>

    <n-modal
      v-model:show="showTestModal"
      preset="card"
      :title="`测试模型 - ${testProviderName}`"
      style="width: 600px"
    >
      <n-spin :show="testing">
        <template v-if="testResult">
          <n-result :status="testResult.success ? 'success' : 'error'"
            :title="testResult.message"
          >
            <template #footer>
              <n-descriptions label-placement="left" bordered :column="1" size="small">
                <n-descriptions-item v-if="testResult.duration_ms != null" label="响应时间">
                  {{ testResult.duration_ms }}ms
                </n-descriptions-item>
                <n-descriptions-item v-if="testResult.response_text" label="模型回复">
                  {{ testResult.response_text }}
                </n-descriptions-item>
                <n-descriptions-item v-if="testResult.error" label="错误信息">
                  <n-text type="error">{{ testResult.error }}</n-text>
                </n-descriptions-item>
              </n-descriptions>
            </template>
          </n-result>
        </template>
        <n-space vertical v-if="testModels.length > 0">
          <div
            v-for="m in testModels"
            :key="m.model_name"
            style="display: flex; align-items: center; gap: 8px"
          >
            <n-tag size="small" style="min-width: 120px">{{ m.model_name }}<span v-if="m.context_window && m.context_window !== 272000" style="margin-left: 4px; opacity: 0.6">{{ (m.context_window / 1000).toFixed(0) }}K</span></n-tag>
            <n-button
              size="small"
              type="primary"
              secondary
              :loading="testingModel === m.model_name"
              @click="handleTestModel(m.model_name)"
            >
              测试
            </n-button>
          </div>
        </n-space>
        <n-empty v-else description="该供应商暂无模型" />
      </n-spin>
    </n-modal>

    <n-modal
      v-model:show="showApplyModal"
      preset="dialog"
      title="应用官方凭证到本机"
      positive-text="确认替换"
      negative-text="取消"
      type="warning"
      :loading="applyingLocal !== null"
      :positive-button-props="{ type: 'warning' }"
      @positive-click="handleApplyLocal"
      style="width: 480px"
    >
      <n-space vertical size="small">
        <n-text>
          将供应商
          <n-text strong>{{ applyTarget?.name }}</n-text>
          的 Codex 官方凭证写入本机
          <n-text code>~/.codex/auth.json</n-text>
          。
        </n-text>
        <n-text depth="3" style="font-size: 13px">
          替换前会备份原凭证；仅写入 auth.json，不会修改本机 config.toml 中的模型或供应商配置。替换后请重启 Codex CLI / Desktop 生效。
        </n-text>
        <n-text depth="3" style="font-size: 13px">
          写入后若本机 Codex CLI 自行刷新令牌，可能使代理内登录失效；代理会尝试从本机同账号凭证自动续期，失败需重新登录。
        </n-text>
        <n-text v-if="applyTargetAccount" depth="3" style="font-size: 13px">
          账号：{{ applyTargetAccount }}
        </n-text>
      </n-space>
    </n-modal>

    <n-modal
      v-model:show="showLoginModal"
      preset="card"
      title="Codex 账号登录"
      style="width: 520px"
      :closable="loginStatusState !== 'pending'"
      :mask-closable="loginStatusState !== 'pending'"
    >
      <n-space vertical size="large" align="center">
        <template v-if="loginStatusState === 'pending'">
          <n-spin size="large" />
          <n-text>正在等待浏览器授权完成…</n-text>
          <n-text depth="3" style="font-size: 12px; text-align: center">
            请点击下方链接在浏览器中完成登录，或复制链接后手动打开：
          </n-text>
          <div class="codex-login-url-box">
            <a
              :href="loginUrl"
              target="_blank"
              rel="noopener"
              class="codex-login-url"
              :title="loginUrl"
            >{{ loginUrl }}</a>
            <n-button size="tiny" secondary @click="copyLoginUrl">复制</n-button>
          </div>
        </template>
        <template v-else-if="loginStatusState === 'completed'">
          <n-result status="success" title="登录成功">
            <template #default>
              <n-text depth="3">
                {{ loginAccount?.email || loginAccount?.chatgpt_account_id || '账号' }}
                <span v-if="loginAccount?.plan_type">（{{ loginAccount.plan_type }}）</span>
                已绑定到本渠道
              </n-text>
            </template>
          </n-result>
        </template>
        <template v-else-if="loginStatusState === 'failed'">
          <n-result status="error" title="登录失败">
            <template #default>
              <n-text type="error" style="word-break: break-all">{{ loginError }}</n-text>
            </template>
          </n-result>
        </template>
      </n-space>
      <template #footer>
        <n-space vertical size="small" style="width: 100%">
          <div style="display: flex; justify-content: space-between; gap: 8px">
            <n-space size="small">
              <n-tooltip trigger="hover" placement="top" style="max-width: 320px">
                <template #trigger>
                  <n-button
                    size="small"
                    :loading="importingLocal"
                    :disabled="!loginProviderId"
                    @click="handleImportLocalLogin"
                  >
                    导入本机 ~/.codex 登录
                  </n-button>
                </template>
                读取本机 codex CLI 的 ~/.codex/auth.json 凭证绑定到该渠道（要求与本渠道同一账号）
              </n-tooltip>
              <n-button
                size="small"
                :disabled="!loginProviderId"
                @click="showPasteJson = !showPasteJson"
              >
                粘贴凭证 JSON
              </n-button>
            </n-space>
            <n-space size="small">
              <n-button
                v-if="loginStatusState === 'failed'"
                size="small"
                type="primary"
                @click="beginCodexLogin(loginProviderId)"
              >
                重试
              </n-button>
              <n-button
                size="small"
                @click="cancelCodexLogin"
              >
                {{ loginStatusState === 'pending' ? '取消' : '关闭' }}
              </n-button>
            </n-space>
          </div>
          <div v-if="showPasteJson" class="codex-paste-box">
            <n-input
              v-model:value="pasteJsonText"
              type="textarea"
              :rows="6"
              placeholder='粘贴完整 auth.json 或其 tokens 对象：{"id_token":"…","access_token":"…","refresh_token":"…","account_id":"…"}'
              :input-props="{ autocapitalize: 'off', spellcheck: false }"
              class="font-mono"
            />
            <div style="display: flex; justify-content: space-between; align-items: center; margin-top: 6px">
              <n-text depth="3" style="font-size: 12px">
                需包含 id_token / access_token / refresh_token；若凭证同时被其他客户端使用，任一侧刷新会使本渠道失效。
              </n-text>
              <n-button
                size="small"
                type="primary"
                :loading="pastingJson"
                :disabled="!loginProviderId"
                @click="handleImportCredentialJson(loginProviderId)"
              >
                绑定凭证
              </n-button>
            </div>
          </div>
          <n-text depth="3" style="font-size: 12px; line-height: 1.5">
            导入模式与本机 codex CLI 共享同一份令牌：任一侧刷新都会使另一侧失效。
            渠道建议使用浏览器完成独立登录；导入适合快速接管已持有的凭证。
          </n-text>
        </n-space>
      </template>
    </n-modal>
  </n-space>
</template>

<script setup lang="ts">
import { ref, reactive, computed, onMounted, onBeforeUnmount } from 'vue'
import { useMessage } from 'naive-ui'
import { api } from '../api'
import type { Provider, ModelCapabilities, CodexAccountSummary, CodexUsageSnapshot, CodexUsageWindow } from '../types'

interface TestResult {
  success: boolean
  message: string
  response_text: string | null
  duration_ms: number | null
  error: string | null
}

const message = useMessage()
const loading = ref(false)
const providers = ref<Provider[]>([])
const gridRef = ref<HTMLElement | null>(null)

type ProviderGroupKey = 'codex' | 'standard'

const codexProviders = computed(() =>
  providers.value.filter((p) => p.provider_kind === 'codex_oauth'),
)
const standardProviders = computed(() =>
  providers.value.filter((p) => p.provider_kind !== 'codex_oauth'),
)
const providerSections = computed(() => [
  { key: 'codex' as const, title: 'Codex 官方（ChatGPT 登录）', items: codexProviders.value },
  { key: 'standard' as const, title: '标准（API Key）', items: standardProviders.value },
])

const DRAG_THRESHOLD = 5

const drag = reactive({
  active: false,
  pending: false,
  id: '',
  kind: '' as ProviderGroupKey | '',
  fromIndex: -1,
  startX: 0,
  startY: 0,
  offsetX: 0,
  offsetY: 0,
  pointerX: 0,
  pointerY: 0,
  width: 0,
  height: 0,
  pointerId: -1,
})
const orderBeforeDrag = ref<Provider[] | null>(null)
const reordering = ref(false)

const dragGhost = computed(() => {
  if (!drag.active || !drag.id) return null
  return providers.value.find((p) => p.id === drag.id) ?? null
})

const dragGhostStyle = computed(() => ({
  width: `${drag.width}px`,
  transform: `translate(${drag.pointerX - drag.offsetX}px, ${drag.pointerY - drag.offsetY}px)`,
}))

function groupItems(kind: ProviderGroupKey): Provider[] {
  return kind === 'codex' ? codexProviders.value : standardProviders.value
}

function applyGroupOrder(kind: ProviderGroupKey, ordered: Provider[]) {
  if (kind === 'codex') {
    providers.value = [...ordered, ...standardProviders.value]
  } else {
    providers.value = [...codexProviders.value, ...ordered]
  }
}

function getGridEl(): HTMLElement | null {
  if (!gridRef.value || !drag.kind) return null
  return gridRef.value.querySelector(`.provider-grid[data-kind="${drag.kind}"]`)
}

function isInteractiveDragTarget(target: EventTarget | null): boolean {
  if (!(target instanceof Element)) return false
  if (target.closest('.provider-drag-handle')) return false
  return Boolean(
    target.closest(
      'button, a, input, textarea, select, .n-switch, .n-button, .n-popconfirm',
    ),
  )
}

function onCardPointerDown(e: PointerEvent, id: string, kind: ProviderGroupKey) {
  if (e.button !== 0 || reordering.value) return
  if (isInteractiveDragTarget(e.target)) return

  const index = groupItems(kind).findIndex((p) => p.id === id)
  if (index < 0) return

  const card = (e.currentTarget as HTMLElement).closest('.provider-card') as HTMLElement | null
  if (!card) return
  const rect = card.getBoundingClientRect()

  drag.pending = true
  drag.active = false
  drag.id = id
  drag.kind = kind
  drag.fromIndex = index
  drag.startX = e.clientX
  drag.startY = e.clientY
  drag.pointerX = e.clientX
  drag.pointerY = e.clientY
  drag.offsetX = e.clientX - rect.left
  drag.offsetY = e.clientY - rect.top
  drag.width = rect.width
  drag.height = rect.height
  drag.pointerId = e.pointerId

  window.addEventListener('pointermove', onDragPointerMove)
  window.addEventListener('pointerup', onDragPointerUp)
  window.addEventListener('pointercancel', onDragPointerUp)
}

function onDragPointerMove(e: PointerEvent) {
  if (!drag.pending && !drag.active) return
  if (drag.pointerId >= 0 && e.pointerId !== drag.pointerId) return
  if (!drag.kind) return

  drag.pointerX = e.clientX
  drag.pointerY = e.clientY

  if (!drag.active) {
    const dx = e.clientX - drag.startX
    const dy = e.clientY - drag.startY
    if (dx * dx + dy * dy < DRAG_THRESHOLD * DRAG_THRESHOLD) return
    drag.active = true
    orderBeforeDrag.value = providers.value.slice()
    document.body.classList.add('provider-dragging')
  }

  e.preventDefault()
  const targetIndex = findDropIndex(e.clientX, e.clientY)
  if (targetIndex < 0) return
  const group = groupItems(drag.kind).slice()
  const fromIndex = group.findIndex((p) => p.id === drag.id)
  if (fromIndex < 0 || fromIndex === targetIndex) return

  const [item] = group.splice(fromIndex, 1)
  group.splice(targetIndex, 0, item)
  applyGroupOrder(drag.kind, group)
}

function findDropIndex(clientX: number, clientY: number): number {
  const grid = getGridEl()
  if (!grid) return -1
  const cards = Array.from(grid.querySelectorAll('.provider-card')) as HTMLElement[]
  if (!cards.length) return -1

  let bestIndex = -1
  let bestDist = Number.POSITIVE_INFINITY
  for (let i = 0; i < cards.length; i++) {
    const rect = cards[i].getBoundingClientRect()
    const cx = rect.left + rect.width / 2
    const cy = rect.top + rect.height / 2
    const dist = (clientX - cx) ** 2 + (clientY - cy) ** 2
    if (dist < bestDist) {
      bestDist = dist
      bestIndex = i
    }
  }
  return bestIndex
}

async function onDragPointerUp(e: PointerEvent) {
  if (drag.pointerId >= 0 && e.pointerId !== drag.pointerId) return
  cleanupDragListeners()

  const wasActive = drag.active
  const snapshot = orderBeforeDrag.value
  // Persist as Codex group then Standard group so DB order matches UI sections.
  const merged = [...codexProviders.value, ...standardProviders.value]
  providers.value = merged
  const ids = merged.map((p) => p.id)
  const changed =
    wasActive &&
    snapshot !== null &&
    (snapshot.length !== ids.length || snapshot.some((p, i) => p.id !== ids[i]))

  drag.pending = false
  drag.active = false
  drag.id = ''
  drag.kind = ''
  drag.pointerId = -1
  orderBeforeDrag.value = null
  document.body.classList.remove('provider-dragging')

  if (!changed || !snapshot) return

  reordering.value = true
  try {
    await api('/api/providers/reorder', {
      method: 'PUT',
      body: JSON.stringify({ ids }),
    })
  } catch (err) {
    providers.value = snapshot
    message.error(`排序保存失败: ${err}`)
  } finally {
    reordering.value = false
  }
}

function cleanupDragListeners() {
  window.removeEventListener('pointermove', onDragPointerMove)
  window.removeEventListener('pointerup', onDragPointerUp)
  window.removeEventListener('pointercancel', onDragPointerUp)
}

const showModal = ref(false)
const isEditing = ref(false)
const editingId = ref('')
const modalLoading = ref(false)

const showTestModal = ref(false)
const testProviderName = ref('')
const testProviderId = ref('')
const testModels = ref<Array<{ model_name: string; context_window: number | null }>>([])
const testing = ref(false)
const testingModel = ref('')
const testResult = ref<TestResult | null>(null)

interface ProbeModelItem {
  id: string
  display_name: string | null
}

interface ProbeModelsResult {
  success: boolean
  message: string
  models: ProbeModelItem[]
  error: string | null
}

const probing = ref(false)
const showProbeModal = ref(false)
const probeResults = ref<ProbeModelItem[]>([])
const probeSelected = ref<string[]>([])

/** Full upstream list; models already in the form stay visible but disabled
 * with an "已存在" suffix, so the dialog matches a raw curl of the upstream
 * models endpoint instead of silently hiding entries. */
const probeOptions = computed(() => {
  const existing = new Set(form.value.models.map((m) => m.model_name))
  return probeResults.value.map((m) => {
    const hasDisplayName = !!m.display_name && m.display_name.toLowerCase() !== m.id.toLowerCase()
    const label = hasDisplayName ? `${m.id}（${m.display_name}）` : m.id
    const disabled = existing.has(m.id)
    return { label: disabled ? `${label}（已存在）` : label, value: m.id, disabled }
  })
})
const probeExistingCount = computed(() => probeOptions.value.filter((o) => o.disabled).length)

const CLAUDE_CLI_UA = 'claude-cli/2.1.181 (external, cli)'

/** Permissive defaults for a model's capability flags — matches the DB
 * defaults (migration 026) so unconfigured models behave as before. */
function defaultCapabilities(): ModelCapabilities {
  return {
    supports_thinking: true,
    supports_tools: true,
    supports_temperature: true,
    supports_top_p: true,
    supports_top_k: true,
    supports_presence_penalty: true,
    supports_frequency_penalty: true,
    supports_seed: true,
    supports_response_format: true,
    supports_stream_options: true,
    supports_stop: true,
    supports_vision: true,
    max_output_tokens: null,
    extra_passthrough: true,
  }
}

/** List of capability toggles for the editor popover. `label` is the user-
 * facing name; `key` is the ModelCapabilities field. */
const CAP_TOGGLES: Array<{ key: keyof ModelCapabilities; label: string }> = [
  { key: 'supports_vision', label: '视觉 / 图像输入' },
  { key: 'supports_thinking', label: '思考 / 推理' },
  { key: 'supports_tools', label: '工具调用' },
  { key: 'supports_temperature', label: 'temperature' },
  { key: 'supports_top_p', label: 'top_p' },
  { key: 'supports_top_k', label: 'top_k' },
  { key: 'supports_presence_penalty', label: 'presence_penalty' },
  { key: 'supports_frequency_penalty', label: 'frequency_penalty' },
  { key: 'supports_seed', label: 'seed' },
  { key: 'supports_response_format', label: 'response_format' },
  { key: 'supports_stream_options', label: 'stream_options' },
  { key: 'supports_stop', label: 'stop' },
  { key: 'extra_passthrough', label: '透传未知参数 (extra)' },
]

interface ProtocolFormItem {
  format: string
  base_url: string
  endpoint_path: string
  is_primary: boolean
}

const form = ref({
  name: '',
  base_url: '',
  upstream_user_agent: '',
  api_key: '',
  /** 'standard' = API-key channel; 'codex' = Codex official (ChatGPT OAuth). */
  provider_kind: 'standard' as 'standard' | 'codex',
  protocols: [] as ProtocolFormItem[],
  models: [] as Array<{
    id?: string
    model_name: string
    target_model?: string | null
    context_window: number | null
    capabilities: ModelCapabilities
  }>,
})

/** Key echoed back from the server when the edit modal opens; the update
 * payload only carries `api_key` when the user actually changed it. */
const originalApiKey = ref('')

const kindOptions = [
  { label: '标准（API Key）', value: 'standard' },
  { label: 'Codex 官方（ChatGPT 登录）', value: 'codex' },
]

const isCodexForm = computed(() => form.value.provider_kind === 'codex')

function isCodexProvider(p: Provider): boolean {
  return p.provider_kind === 'codex_oauth'
}

const editingCodexAccount = computed<CodexAccountSummary | null>(() => {
  if (!isEditing.value) return null
  return providers.value.find((p) => p.id === editingId.value)?.codex_account ?? null
})

/** Official Codex model slugs (matches the backend seed list / current Codex picker). */
const CODEX_PRESET_MODELS = [
  'gpt-6.3-astra',
  'gpt-6.2-astra',
  'gpt-6.2-sol',
  'gpt-6.1-terra',
  'gpt-6.1-sol',
  'gpt-6-astra',
  'gpt-6-sol',
  'gpt-6-luna',
  'gpt-5.6-luna',
]

const refreshingOfficialModels = ref(false)

async function handleRefreshOfficialModels() {
  if (!editingId.value) return
  refreshingOfficialModels.value = true
  try {
    await api(`/api/codex/accounts/${editingId.value}/models`, { method: 'POST' })
    await fetchProviders()
    refillEditingCodexModels()
    message.success('已同步官方模型列表')
  } catch (err) {
    message.error(`刷新官方模型失败: ${err}`)
  } finally {
    refreshingOfficialModels.value = false
  }
}

function applyCodexPresetModels() {
  const existing = new Set(form.value.models.map((m) => m.model_name))
  const additions = CODEX_PRESET_MODELS.filter((m) => !existing.has(m)).map((m) => ({
    model_name: m,
    context_window: null,
    capabilities: defaultCapabilities(),
  }))
  if (!additions.length) {
    message.info('预设模型均已存在')
    return
  }
  form.value.models = [...form.value.models, ...additions]
}

function codexStatusType(status: string): 'success' | 'error' | 'warning' {
  if (status === 'active') return 'success'
  if (status === 'expired') return 'error'
  return 'warning'
}

function codexStatusText(account: CodexAccountSummary): string {
  if (account.status === 'active') return '正常'
  if (account.status === 'expired') return '登录失效'
  return '未登录'
}

function formatExpiry(rfc3339: string): string {
  const d = new Date(rfc3339)
  return Number.isNaN(d.getTime()) ? rfc3339 : d.toLocaleString()
}

// ---- Codex usage quota ----
const usageByProvider = ref<Record<string, CodexUsageSnapshot | undefined>>({})
const usageErrorByProvider = ref<Record<string, string>>({})
const usageLoading = ref<Record<string, boolean>>({})

function formatPercent(v: number): string {
  return Number.isInteger(v) ? String(v) : v.toFixed(1)
}

function formatResetAfter(seconds: number | null | undefined): string {
  if (seconds == null || seconds < 0) return ''
  const h = Math.floor(seconds / 3600)
  const m = Math.floor((seconds % 3600) / 60)
  if (h > 0) return `约 ${h} 小时 ${m} 分钟后刷新`
  if (m > 0) return `约 ${m} 分钟后刷新`
  return `约 ${seconds} 秒后刷新`
}

function formatResetText(w: CodexUsageWindow): string {
  if (w.reset_after_seconds != null && w.reset_after_seconds >= 0) {
    return formatResetAfter(w.reset_after_seconds)
  }
  return w.reset_at ? `刷新时间 ${formatExpiry(w.reset_at)}` : ''
}

function usageProgressStatus(
  snap: CodexUsageSnapshot,
  w: CodexUsageWindow,
): 'success' | 'warning' | 'error' {
  if (!snap.allowed) return 'error'
  if (snap.limit_reached || w.remaining_percent <= 10) return 'warning'
  return 'success'
}

async function fetchCodexUsage(providerId: string, force = false) {
  usageLoading.value = { ...usageLoading.value, [providerId]: true }
  try {
    const q = force ? '?force=1' : ''
    const snap = await api<CodexUsageSnapshot>(`/api/codex/accounts/${providerId}/usage${q}`)
    usageByProvider.value = { ...usageByProvider.value, [providerId]: snap }
    usageErrorByProvider.value = { ...usageErrorByProvider.value, [providerId]: '' }
  } catch (e) {
    usageErrorByProvider.value = {
      ...usageErrorByProvider.value,
      [providerId]: e instanceof Error ? e.message : String(e),
    }
  } finally {
    usageLoading.value = { ...usageLoading.value, [providerId]: false }
  }
}

async function fetchAllCodexUsage() {
  const ids = providers.value
    .filter((p) => isCodexProvider(p) && p.codex_account?.status === 'active')
    .map((p) => p.id)
  await Promise.all(ids.map((id) => fetchCodexUsage(id, false)))
}

// ---- Apply Codex credentials to local ~/.codex ----
const showApplyModal = ref(false)
const applyTarget = ref<Provider | null>(null)
const applyingLocal = ref<string | null>(null)

const applyTargetAccount = computed(() => {
  const acc = applyTarget.value?.codex_account
  if (!acc || acc.status === 'missing') return ''
  const who = acc.email || acc.chatgpt_account_id || '未知账号'
  return acc.plan_type ? `${who}（${acc.plan_type}）` : who
})

function confirmApplyLocal(p: Provider) {
  if (p.codex_account?.status !== 'active') {
    message.warning('请先登录 Codex 官方账号后再应用')
    return
  }
  applyTarget.value = p
  showApplyModal.value = true
}

interface ApplyLocalResult {
  auth_path: string
  auth_backed_up: boolean
  config_switched_to_official: boolean
  model: string | null
}

async function handleApplyLocal() {
  const p = applyTarget.value
  if (!p) return false
  applyingLocal.value = p.id
  try {
    const result = await api<ApplyLocalResult>(`/api/codex/accounts/${p.id}/apply-local`, {
      method: 'POST',
    })
    const parts: string[] = []
    parts.push(result.auth_backed_up ? '已备份并替换本机 auth.json' : '已写入本机 auth.json')
    parts.push('未改动 config.toml 模型配置')
    parts.push('请重启 Codex CLI / Desktop 后生效')
    message.success(parts.join('；'))
    showApplyModal.value = false
    applyTarget.value = null
  } catch (err) {
    message.error(`应用失败: ${err}`)
    return false
  } finally {
    applyingLocal.value = null
  }
  return true
}

// ---- Codex OAuth login flow ----
const showLoginModal = ref(false)
const loginStatusState = ref<'idle' | 'pending' | 'completed' | 'failed'>('idle')
const loginError = ref('')
const loginUrl = ref('')
const loginId = ref('')
const loginAccount = ref<CodexAccountSummary | null>(null)
const loginProviderId = ref('')
const importingLocal = ref(false)
const refreshingToken = ref('')
const showPasteJson = ref(false)
const pasteJsonText = ref('')
const pastingJson = ref(false)
const echoingJson = ref(false)
let loginPollTimer: ReturnType<typeof setInterval> | null = null

function stopLoginPolling() {
  if (loginPollTimer !== null) {
    clearInterval(loginPollTimer)
    loginPollTimer = null
  }
}

onBeforeUnmount(stopLoginPolling)

function scheduleCloseLoginModal() {
  window.setTimeout(() => {
    if (loginStatusState.value === 'completed') {
      showLoginModal.value = false
      loginStatusState.value = 'idle'
    }
  }, 1200)
}

async function markLoginCompleted(account: CodexAccountSummary) {
  loginAccount.value = account
  loginStatusState.value = 'completed'
  stopLoginPolling()
  await fetchProviders()
  refillEditingCodexModels()
  scheduleCloseLoginModal()
}

function refillEditingCodexModels() {
  if (!isEditing.value || !showModal.value) return
  const row = providers.value.find((p) => p.id === editingId.value)
  if (!row) return
  form.value.models = row.models.map((m) => ({
    id: m.id,
    model_name: m.model_name,
    target_model: m.target_model ?? null,
    context_window: m.context_window ?? null,
    capabilities: { ...defaultCapabilities(), ...(m.capabilities ?? {}) },
  }))
}

/** If the login session vanished mid-poll, the callback may already have
 * persisted tokens — recover UI state from the provider list. */
async function recoverLoginFromProvider(): Promise<boolean> {
  await fetchProviders()
  const p = providers.value.find((x) => x.id === loginProviderId.value)
  const account = p?.codex_account
  if (account && account.status === 'active') {
    await markLoginCompleted(account)
    return true
  }
  return false
}

function accountFromStatusPayload(s: Record<string, unknown>): CodexAccountSummary | null {
  if (s.status === 'completed') {
    const nested = s.account
    if (nested && typeof nested === 'object') {
      return nested as CodexAccountSummary
    }
    // Older builds flattened the summary (and overwrote status with "active").
    return s as unknown as CodexAccountSummary
  }
  // Flattened payload where account.status overwrote the login tag.
  if (
    s.status === 'active' &&
    (s.email || s.chatgpt_account_id || s.provider_id)
  ) {
    return s as unknown as CodexAccountSummary
  }
  return null
}

async function copyLoginUrl() {
  if (!loginUrl.value) {
    message.warning('暂无登录链接')
    return
  }
  try {
    await navigator.clipboard.writeText(loginUrl.value)
    message.success('已复制登录链接')
  } catch {
    message.error('复制失败，请手动选中链接复制')
  }
}

/** Kick off (or restart) the browser OAuth flow for a provider and poll the
 * backend login session until it completes/fails. */
async function beginCodexLogin(providerId: string) {
  loginProviderId.value = providerId
  loginStatusState.value = 'pending'
  loginError.value = ''
  loginAccount.value = null
  loginId.value = ''
  showLoginModal.value = true
  stopLoginPolling()
  try {
    const r = await api<{ login_id: string; authorize_url: string }>('/api/codex/login/start', {
      method: 'POST',
      body: JSON.stringify({ provider_id: providerId }),
    })
    loginUrl.value = r.authorize_url
    loginId.value = r.login_id
    loginPollTimer = setInterval(async () => {
      try {
        const status = await api<{ result: Record<string, unknown> }>(
          `/api/codex/login/${r.login_id}/status`,
        )
        const s = status.result
        const account = accountFromStatusPayload(s)
        if (account) {
          await markLoginCompleted(account)
        } else if (s.status === 'failed') {
          loginError.value = String(s.error || '未知错误')
          loginStatusState.value = 'failed'
          stopLoginPolling()
        }
      } catch (err) {
        // Session removed after callback: recover from persisted account, else fail.
        if (await recoverLoginFromProvider()) return
        loginError.value = err instanceof Error ? err.message : String(err)
        loginStatusState.value = 'failed'
        stopLoginPolling()
      }
    }, 1500)
  } catch (err) {
    loginError.value = err instanceof Error ? err.message : String(err)
    loginStatusState.value = 'failed'
  }
}

function cancelCodexLogin() {
  stopLoginPolling()
  if (loginStatusState.value === 'pending' && loginId.value) {
    void api(`/api/codex/login/${loginId.value}/cancel`, { method: 'POST' }).catch(() => {})
  }
  showLoginModal.value = false
  loginStatusState.value = 'idle'
  loginId.value = ''
}

/** Import credentials from the local official codex CLI (~/.codex/auth.json). */
async function handleImportLocalLogin() {
  if (!loginProviderId.value) return
  // Import is an alternative to browser OAuth — cancel any in-flight session
  // so we are not left polling a doomed callback while tokens are already saved.
  stopLoginPolling()
  if (loginId.value) {
    void api(`/api/codex/login/${loginId.value}/cancel`, { method: 'POST' }).catch(() => {})
    loginId.value = ''
  }
  importingLocal.value = true
  try {
    const account = await api<CodexAccountSummary>('/api/codex/import-local', {
      method: 'POST',
      body: JSON.stringify({ provider_id: loginProviderId.value }),
    })
    if (showLoginModal.value) {
      await markLoginCompleted(account)
    } else {
      await fetchProviders()
      refillEditingCodexModels()
    }
    message.success(`已导入本机 Codex 登录${account.email ? `（${account.email}）` : ''}`)
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err)
    if (showLoginModal.value) {
      loginError.value = msg
      loginStatusState.value = 'failed'
    } else {
      message.error(`导入失败: ${msg}`)
    }
  } finally {
    importingLocal.value = false
  }
}

/** Bind user-pasted credential JSON (full auth.json or the tokens object) to
 * a channel. Works from both the login modal and the edit modal. */
async function handleImportCredentialJson(providerId: string) {
  if (!providerId) return
  if (!pasteJsonText.value.trim()) {
    message.warning('请先粘贴凭证 JSON')
    return
  }
  pastingJson.value = true
  try {
    const account = await api<CodexAccountSummary>('/api/codex/import-json', {
      method: 'POST',
      body: JSON.stringify({ provider_id: providerId, credential_json: pasteJsonText.value }),
    })
    pasteJsonText.value = ''
    showPasteJson.value = false
    if (showLoginModal.value) {
      await markLoginCompleted(account)
    } else {
      await fetchProviders()
      refillEditingCodexModels()
    }
    message.success(`凭证已绑定${account.email ? `（${account.email}）` : ''}`)
  } catch (err) {
    const msg = err instanceof Error ? err.message : String(err)
    if (showLoginModal.value) {
      loginError.value = msg
      loginStatusState.value = 'failed'
    } else {
      message.error(`绑定失败: ${msg}`)
    }
  } finally {
    pastingJson.value = false
  }
}

/** Echo the channel's stored credential JSON (auth.json-shaped) into the box
 * for copying or round-trip re-binding. */
async function handleShowCredentialJson(providerId: string) {
  echoingJson.value = true
  try {
    const doc = await api<Record<string, unknown>>(
      `/api/codex/accounts/${providerId}/credential`,
    )
    pasteJsonText.value = JSON.stringify(doc, null, 2)
    showPasteJson.value = true
    message.success('已回显当前凭证 JSON，可复制或修改后重新绑定')
  } catch (err) {
    message.error(`读取凭证失败: ${err}`)
  } finally {
    echoingJson.value = false
  }
}

async function handleRefreshCodexToken(providerId: string) {
  refreshingToken.value = providerId
  try {
    await api(`/api/codex/accounts/${providerId}/refresh`, { method: 'POST' })
    message.success('令牌已刷新')
    await fetchProviders()
  } catch (err) {
    message.error(`刷新失败: ${err}`)
  } finally {
    refreshingToken.value = ''
  }
}

const formatOptions = [
  { label: 'OpenAI Completions', value: 'completions' },
  { label: 'OpenAI Responses', value: 'responses' },
  { label: 'Anthropic', value: 'anthropic' },
  { label: 'Gemini', value: 'gemini' },
]

const DEFAULT_ENDPOINT_BY_FORMAT: Record<string, string> = {
  // Completions 不再带版本段：不同网关前缀各异（/v1、/v4、/api/v3…），
  // 版本段由 Base URL 或用户显式填写的 Endpoint 提供。
  completions: '/chat/completions',
  responses: '/v1/responses',
  anthropic: '/v1/messages',
  gemini: '/v1beta/models/{model}:generateContent',
}

function defaultEndpointHint(format: string): string {
  return DEFAULT_ENDPOINT_BY_FORMAT[format] || ''
}

function endpointPlaceholder(format: string): string {
  if (format === 'completions') {
    return '必填，完整路径随上游而定，例如: /v1/chat/completions'
  }
  return `Endpoint，留空使用默认路径（${defaultEndpointHint(format)}）`
}

const formatColorMap: Record<string, string> = {
  completions: 'success',
  responses: 'info',
  anthropic: 'warning',
  gemini: 'purple',
}

/** Formats shown on a provider card — all configured protocols, falling back
 * to the legacy single-format field for pre-028 data. */
function providerFormats(p: Provider): string[] {
  if (p.protocols?.length) return p.protocols.map((x) => x.format)
  return [p.format]
}

/** Pick the first format not yet configured, for the "+ 添加协议" default. */
function nextUnusedFormat(): string {
  const used = new Set(form.value.protocols.map((p) => p.format))
  return formatOptions.find((o) => !used.has(o.value))?.value || 'completions'
}

function addProtocol() {
  form.value.protocols = [
    ...form.value.protocols,
    { format: nextUnusedFormat(), base_url: '', endpoint_path: '', is_primary: false },
  ]
}

function removeProtocol(index: number) {
  if (form.value.protocols.length <= 1) return
  const wasPrimary = form.value.protocols[index].is_primary
  form.value.protocols = form.value.protocols.filter((_, i) => i !== index)
  if (wasPrimary && form.value.protocols.length > 0) {
    form.value.protocols[0].is_primary = true
  }
}

function setPrimaryProtocol(index: number) {
  form.value.protocols = form.value.protocols.map((p, i) => ({
    ...p,
    is_primary: i === index,
  }))
}

function addModel() {
  form.value.models = [
    ...form.value.models,
    { model_name: '', context_window: null, capabilities: defaultCapabilities() },
  ]
}

function removeModel(index: number) {
  form.value.models = form.value.models.filter((_, i) => i !== index)
}

function openCreateModal() {
  isEditing.value = false
  editingId.value = ''
  form.value = {
    name: '',
    base_url: '',
    upstream_user_agent: '',
    api_key: '',
    provider_kind: 'standard',
    protocols: [{ format: 'completions', base_url: '', endpoint_path: '', is_primary: true }],
    models: [],
  }
  showModal.value = true
}

function openEditModal(row: Provider) {
  isEditing.value = true
  editingId.value = row.id
  const protocols: ProtocolFormItem[] = row.protocols?.length
    ? row.protocols.map((p) => ({
        format: p.format,
        base_url: p.base_url || '',
        endpoint_path: p.endpoint_path || '',
        is_primary: !!p.is_primary,
      }))
    : [
        {
          format: row.format,
          base_url: '',
          endpoint_path: row.endpoint_path || '',
          is_primary: true,
        },
      ]
  if (!protocols.some((p) => p.is_primary)) protocols[0].is_primary = true
  form.value = {
    name: row.name,
    base_url: row.base_url,
    upstream_user_agent: row.upstream_user_agent || '',
    api_key: '',
    provider_kind: row.provider_kind === 'codex_oauth' ? 'codex' : 'standard',
    protocols,
    models: row.models.map((m) => ({
      id: m.id,
      model_name: m.model_name,
      target_model: m.target_model ?? null,
      context_window: m.context_window ?? null,
      capabilities: { ...defaultCapabilities(), ...(m.capabilities ?? {}) },
    })),
  }
  originalApiKey.value = ''
  showModal.value = true
  // Echo the stored key back into the form (fetched separately so the
  // provider list response never carries key material). On failure the field
  // stays blank and the "留空则不修改" placeholder still applies.
  api<string | null>(`/api/providers/${row.id}/api-key`)
    .then((key) => {
      if (editingId.value === row.id) {
        form.value.api_key = key || ''
        originalApiKey.value = key || ''
      }
    })
    .catch(() => {})
}

function openTestModal(row: Provider) {
  testProviderName.value = row.name
  testProviderId.value = row.id
  testModels.value = row.models.map((m) => ({ model_name: m.model_name, context_window: m.context_window ?? null }))
  testResult.value = null
  testingModel.value = ''
  showTestModal.value = true
}

// ---- Capability editor ----
const showCapModal = ref(false)
const capEditingIndex = ref<number | null>(null)

function openCapModal(index: number) {
  capEditingIndex.value = index
  showCapModal.value = true
}

/** True when a model's capabilities differ from the permissive defaults —
 * used to highlight the "能力" button so the user can see which models have
 * custom parameter filtering applied. */
function hasNonPermissiveCaps(index: number): boolean {
  const caps = form.value.models[index]?.capabilities
  if (!caps) return false
  const def = defaultCapabilities()
  return (Object.keys(def) as Array<keyof ModelCapabilities>).some((k) => {
    if (k === 'max_output_tokens') {
      return caps[k] !== null
    }
    return caps[k] !== def[k]
  })
}

function resetCaps(index: number) {
  if (form.value.models[index]) {
    form.value.models[index].capabilities = defaultCapabilities()
  }
}

async function handleTestModel(modelName: string) {
  testingModel.value = modelName
  testResult.value = null
  testing.value = true

  try {
    testResult.value = await api<TestResult>('/api/models/test', {
      method: 'POST',
      body: JSON.stringify({ model_name: modelName, provider_id: testProviderId.value }),
    })
  } catch (e) {
    testResult.value = {
      success: false,
      message: '请求失败',
      response_text: null,
      duration_ms: null,
      error: e instanceof Error ? e.message : String(e),
    }
  } finally {
    testing.value = false
    testingModel.value = ''
  }
}

/** Fetch the upstream model list for EVERY configured protocol (each with its
 * own effective base URL / endpoint) and merge the results, deduped by model
 * id. Edit mode with a blank key field falls back to the stored key
 * server-side. */
async function handleProbeModels() {
  if (isCodexForm.value) {
    message.info('Codex 官方渠道请使用「刷新官方模型」或「填入官方预设模型」')
    return
  }
  if (!form.value.base_url.trim()) {
    message.error('请先填写 Base URL')
    return
  }
  probing.value = true
  const merged = new Map<string, ProbeModelItem>()
  const failures: string[] = []
  try {
    for (const proto of form.value.protocols) {
      try {
        const result = await api<ProbeModelsResult>('/api/providers/probe-models', {
          method: 'POST',
          body: JSON.stringify({
            provider_id: isEditing.value ? editingId.value : null,
            base_url: proto.base_url.trim() || form.value.base_url.trim(),
            format: proto.format,
            endpoint_path: proto.endpoint_path?.trim() || null,
            api_key: form.value.api_key?.trim() || null,
            upstream_user_agent: form.value.upstream_user_agent?.trim() || null,
            provider_kind: form.value.provider_kind === 'codex' ? form.value.provider_kind : null,
          }),
        })
        if (!result.success) {
          failures.push(proto.format)
          continue
        }
        for (const m of result.models) {
          if (!merged.has(m.id)) merged.set(m.id, m)
        }
      } catch {
        failures.push(proto.format)
      }
    }
    if (failures.length && merged.size === 0) {
      message.error(`所有协议探测均失败（${failures.join('、')}），请检查 Base URL / API Key`)
      return
    }
    if (failures.length) {
      message.warning(`部分协议探测失败：${failures.join('、')}`)
    }
    probeResults.value = Array.from(merged.values())
    probeSelected.value = []
    if (probeResults.value.length === 0) {
      message.info('探测到的模型均已存在')
      return
    }
    showProbeModal.value = true
  } finally {
    probing.value = false
  }
}

function confirmProbeImport() {
  if (probeSelected.value.length === 0) return
  form.value.models = [
    ...form.value.models,
    ...probeSelected.value.map((id) => ({
      model_name: id,
      context_window: null,
      capabilities: defaultCapabilities(),
    })),
  ]
  message.success(`已导入 ${probeSelected.value.length} 个模型`)
  showProbeModal.value = false
}

async function handleSubmit() {
  if (!form.value.name) {
    message.warning('请填写必填字段')
    return false
  }
  const nameValid = /^[A-Za-z][A-Za-z0-9_-]*$/.test(form.value.name)
  if (!nameValid) {
    message.error('供应商名称仅支持英文字母、数字、- 与 _，必须以字母开头')
    return false
  }
  const dup = providers.value.find(
    (p) => p.id !== editingId.value && p.name.toLowerCase() === form.value.name.toLowerCase(),
  )
  if (dup) {
    message.error(`供应商名称 '${form.value.name}' 已存在`)
    return false
  }
  if (!form.value.models.length || form.value.models.some((m) => !m.model_name.trim())) {
    message.warning('请至少配置一个模型名称')
    return false
  }

  const modelsPayload = form.value.models.map((m) => ({
    id: m.id,
    model_name: m.model_name,
    target_model: m.target_model ?? null,
    context_window: m.context_window,
    capabilities: m.capabilities,
  }))

  // ---- Codex official channel: fixed contract, no API key, no protocols. ----
  if (isCodexForm.value) {
    modalLoading.value = true
    try {
      if (isEditing.value) {
        await api(`/api/providers/${editingId.value}`, {
          method: 'PUT',
          body: JSON.stringify({
            name: form.value.name,
            provider_kind: 'codex_oauth',
            models: modelsPayload,
          }),
        })
        message.success('Codex 渠道更新成功')
        showModal.value = false
        await fetchProviders()
      } else {
        const newId = await api<string>('/api/providers', {
          method: 'POST',
          body: JSON.stringify({
            name: form.value.name,
            base_url: '',
            format: 'responses',
            provider_kind: 'codex',
            api_key: '',
            models: modelsPayload.map(({ id: _id, ...rest }) => rest),
          }),
        })
        message.success('Codex 渠道已创建，开始登录…')
        showModal.value = false
        await fetchProviders()
        beginCodexLogin(newId)
      }
    } catch (err) {
      message.error(`${isEditing.value ? '更新' : '创建'}失败: ${err}`)
    } finally {
      modalLoading.value = false
    }
    return false
  }

  if (!isEditing.value && !form.value.api_key) {
    message.warning('请输入 API Key')
    return false
  }
  if (!form.value.protocols.length) {
    message.warning('至少配置一条上游协议')
    return false
  }
  const protoFormats = form.value.protocols.map((p) => p.format)
  if (new Set(protoFormats).size !== protoFormats.length) {
    message.error('上游协议不能重复配置同一格式')
    return false
  }
  // Completions 网关的版本段各异（/v1、/v4、/api/v3…），路径必须显式输入。
  if (form.value.protocols.some((p) => p.format === 'completions' && !p.endpoint_path.trim())) {
    message.error('Completions 协议需显式填写 Endpoint（不同上游版本段不同，如 /v1/chat/completions；也可在 Base URL 中带版本段后填 /chat/completions）')
    return false
  }

  // The primary protocol also mirrors onto the legacy flat format /
  // endpoint_path fields (kept for older API consumers).
  const primary = form.value.protocols.find((p) => p.is_primary) || form.value.protocols[0]
  const protocolsPayload = form.value.protocols.map((p) => ({
    format: p.format,
    base_url: p.base_url.trim() || null,
    endpoint_path: p.endpoint_path.trim() || null,
    is_primary: p === primary,
  }))

  modalLoading.value = true
  try {
    if (isEditing.value) {
      const body: Record<string, unknown> = {
        name: form.value.name,
        base_url: form.value.base_url,
        format: primary.format,
        endpoint_path: primary.endpoint_path.trim() || null,
        upstream_user_agent: form.value.upstream_user_agent || '',
        protocols: protocolsPayload,
        models: modelsPayload,
      }
      if (form.value.api_key && form.value.api_key !== originalApiKey.value) {
        body.api_key = form.value.api_key
      }
      await api(`/api/providers/${editingId.value}`, {
        method: 'PUT',
        body: JSON.stringify(body),
      })
      message.success('供应商更新成功')
    } else {
      await api('/api/providers', {
        method: 'POST',
        body: JSON.stringify({
          name: form.value.name,
          base_url: form.value.base_url,
          format: primary.format,
          endpoint_path: primary.endpoint_path.trim() || null,
          upstream_user_agent: form.value.upstream_user_agent || '',
          api_key: form.value.api_key,
          protocols: protocolsPayload,
          models: modelsPayload.map(({ id: _id, ...rest }) => rest),
        }),
      })
      message.success('供应商创建成功')
    }
    showModal.value = false
    await fetchProviders()
  } catch (err) {
    message.error(`${isEditing.value ? '更新' : '创建'}失败: ${err}`)
  } finally {
    modalLoading.value = false
  }
  return false
}

async function handleToggle(id: string, enabled: boolean) {
  try {
    await api(`/api/providers/${id}/toggle`, { method: 'PUT' })
    message.success(enabled ? '供应商已启用' : '供应商已禁用')
    await fetchProviders()
  } catch (err) {
    message.error(`操作失败: ${err}`)
  }
}

function deleteConfirmText(p: Provider): string {
  if (isCodexProvider(p)) {
    return '确认删除此 Codex 渠道？已登录的账号凭证将一并移除。'
  }
  return '确认删除此供应商？'
}

async function handleDelete(p: Provider) {
  try {
    await api(`/api/providers/${p.id}`, { method: 'DELETE' })
    message.success('供应商已删除')
    await fetchProviders()
  } catch (err) {
    message.error(`删除失败: ${err}`)
  }
}

async function fetchProviders() {
  loading.value = true
  try {
    providers.value = await api<Provider[]>('/api/providers')
    void fetchAllCodexUsage()
  } catch (err) {
    console.error('Failed to load providers:', err)
  } finally {
    loading.value = false
  }
}

onMounted(fetchProviders)

onBeforeUnmount(() => {
  cleanupDragListeners()
  document.body.classList.remove('provider-dragging')
})
</script>

<style>
body.provider-dragging,
body.provider-dragging * {
  cursor: grabbing !important;
  user-select: none !important;
}
</style>

<style scoped>
.provider-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
}

.provider-grid-wrap {
  min-width: 0;
  display: flex;
  flex-direction: column;
  gap: 24px;
}

.provider-section {
  min-width: 0;
}

.provider-section-header {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-bottom: 12px;
}

.provider-section-title {
  font-size: 14px;
  color: var(--text-1);
}

.provider-grid {
  display: grid;
  grid-template-columns: repeat(auto-fill, minmax(360px, 1fr));
  gap: 16px;
}

.provider-reorder-move {
  transition: transform 0.2s ease;
}

.provider-card {
  position: relative;
  background: var(--bg-elevated);
  border: 1px solid var(--border);
  border-radius: 12px;
  padding: 16px 16px 14px;
  display: flex;
  flex-direction: column;
  gap: 12px;
  transition: box-shadow 0.2s, transform 0.15s, opacity 0.15s, border-color 0.15s;
  overflow: hidden;
  min-width: 0;
}

.provider-card--codex {
  gap: 14px;
  padding-bottom: 12px;
}

.provider-card:hover {
  box-shadow: var(--shadow-md);
  transform: translateY(-1px);
}

.provider-card--disabled {
  opacity: 0.5;
}

.provider-card--placeholder {
  opacity: 0.35;
  border-style: dashed;
  box-shadow: none;
  transform: none;
}

.provider-card--placeholder:hover {
  box-shadow: none;
  transform: none;
}

.provider-drag-handle {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  flex-shrink: 0;
  width: 20px;
  height: 28px;
  margin-top: 2px;
  margin-right: 2px;
  border-radius: 4px;
  cursor: grab;
  color: var(--text-3);
  user-select: none;
  touch-action: none;
}

.provider-drag-handle:hover {
  background: var(--bg-sunken);
  color: var(--text-2);
}

.provider-drag-grip {
  width: 10px;
  height: 16px;
  background-image: radial-gradient(circle, currentColor 1.1px, transparent 1.2px);
  background-size: 5px 5px;
  background-position: 0 0;
  opacity: 0.85;
}

.provider-drag-ghost {
  position: fixed;
  top: 0;
  left: 0;
  z-index: 4000;
  pointer-events: none;
  will-change: transform;
}

.provider-card--ghost {
  box-shadow: var(--shadow-md);
  opacity: 0.92;
  transform: none;
  cursor: grabbing;
}

.provider-card-bar {
  position: absolute;
  top: 0;
  left: 0;
  right: 0;
  height: 3px;
  background: var(--accent);
}

.provider-card[data-format="completions"] .provider-card-bar {
  background: var(--success);
}
.provider-card[data-format="responses"] .provider-card-bar {
  background: var(--info);
}
.provider-card[data-format="anthropic"] .provider-card-bar {
  background: var(--warning);
}
.provider-card[data-format="gemini"] .provider-card-bar {
  background: #a855f7;
}

.provider-card-header {
  display: flex;
  justify-content: space-between;
  align-items: flex-start;
  gap: 12px;
  touch-action: none;
  user-select: none;
  cursor: grab;
}

.provider-card-title {
  display: flex;
  flex-direction: column;
  align-items: flex-start;
  gap: 6px;
  min-width: 0;
  flex: 1;
}

.provider-card-badges {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}

.provider-card-name {
  font-weight: 600;
  font-size: 16px;
  color: var(--text-1);
  line-height: 1.3;
  word-break: break-word;
}

.provider-card-url {
  font-size: 12px;
  word-break: break-all;
  line-height: 1.45;
}

.provider-card-models {
  display: flex;
  flex-direction: column;
  gap: 8px;
  min-width: 0;
}

.provider-card-models-list {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
  max-height: 88px;
  overflow-y: auto;
  padding-right: 2px;
}

.provider-model-tag {
  font-size: 11px;
  background: var(--bg-sunken) !important;
}

.provider-card-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 4px;
  padding-top: 10px;
  border-top: 1px solid var(--border);
  margin-top: auto;
}

.codex-panel-label {
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.02em;
  color: var(--text-3);
  text-transform: none;
}

/* Codex usage quota block on provider cards */
.codex-usage {
  display: flex;
  flex-direction: column;
  gap: 10px;
  padding: 10px 12px;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--bg-sunken, transparent);
}

.codex-usage-loading {
  font-size: 12px;
  color: var(--text-3);
}

.codex-usage-row {
  display: flex;
  flex-direction: column;
  gap: 4px;
}

.codex-usage-meta {
  display: flex;
  justify-content: space-between;
  align-items: baseline;
  gap: 10px;
  font-size: 12px;
  color: var(--text-2);
}

.codex-usage-label {
  flex-shrink: 0;
  font-weight: 500;
}

.codex-usage-pct {
  text-align: right;
  line-height: 1.35;
}

.codex-usage-reset {
  font-size: 11px;
  line-height: 1.35;
}

/* Codex account panel on provider cards */
.codex-account-panel {
  display: flex;
  flex-direction: column;
  gap: 8px;
  font-size: 12px;
  color: var(--text-2);
  padding: 10px 12px;
  border: 1px dashed var(--border);
  border-radius: 8px;
}

.codex-account-main {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
}

.codex-account-email {
  font-weight: 500;
  font-size: 13px;
  color: var(--text-1);
  word-break: break-all;
  line-height: 1.4;
}

.codex-account-plan {
  font-size: 11px;
  padding: 2px 8px;
  border-radius: 999px;
  background: rgba(99, 102, 241, 0.15);
  color: #818cf8;
  flex-shrink: 0;
}

.codex-account-expiry {
  font-size: 11px;
  color: var(--text-3);
  line-height: 1.4;
}

.codex-account-error {
  font-size: 11px;
  color: var(--error, #f85149);
  word-break: break-all;
  line-height: 1.4;
  margin-top: 2px;
}

.codex-edit-account {
  display: flex;
  align-items: center;
  gap: 8px;
  font-size: 13px;
}

.codex-login-url-box {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  width: 100%;
  padding: 10px 12px;
  border: 1px solid var(--border);
  border-radius: 8px;
  background: var(--bg-sunken, transparent);
  box-sizing: border-box;
}

.codex-paste-box {
  width: 100%;
  padding: 10px 12px;
  border: 1px dashed var(--border);
  border-radius: 8px;
  background: var(--bg-sunken, transparent);
  box-sizing: border-box;
}

.codex-login-url {
  flex: 1;
  min-width: 0;
  font-size: 12px;
  line-height: 1.45;
  word-break: break-all;
  color: var(--accent, #4b9eff);
  text-align: left;
}

.protocol-list {
  display: flex;
  flex-direction: column;
  gap: 8px;
  width: 100%;
}

.protocol-row {
  display: flex;
  flex-direction: column;
  gap: 6px;
  padding: 8px;
  border: 1px dashed var(--border);
  border-radius: 6px;
}

.protocol-row-main {
  display: flex;
  align-items: center;
  gap: 8px;
}
</style>
