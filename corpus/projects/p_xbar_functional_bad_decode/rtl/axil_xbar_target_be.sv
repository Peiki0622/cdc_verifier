// Per-target downstream backend (clock domain `m_aclk[j]` / `m_aresetn[j]`).
// Performs independent Read and Write work-conserving QoS WRR arbitration,
// drives split-handshake AW/W and AR holding stages, and routes R/B responses back.

module axil_xbar_target_be #(
    parameter integer ADDR_W = 32,
    parameter integer DATA_W = 32
) (
    input  logic                              clk,
    input  logic                              rst_n,

    // Inbound CDC FIFO read ports from Initiators i = 0..3
    input  logic [3:0]                        ar_cdc_rd_valid,
    output logic [3:0]                        ar_cdc_rd_ready,
    input  logic [4*(ADDR_W+7)-1:0]           ar_cdc_rd_data,

    input  logic [3:0]                        wr_cdc_rd_valid,
    output logic [3:0]                        wr_cdc_rd_ready,
    input  logic [4*(DATA_W+(DATA_W/8)+ADDR_W+7)-1:0] wr_cdc_rd_data,

    // Outbound CDC FIFO write ports to Initiators i = 0..3
    output logic [3:0]                        r_cdc_wr_valid,
    input  logic [3:0]                        r_cdc_wr_ready,
    output logic [4*(DATA_W+2)-1:0]           r_cdc_wr_data,

    output logic [3:0]                        b_cdc_wr_valid,
    input  logic [3:0]                        b_cdc_wr_ready,
    output logic [4*2-1:0]                    b_cdc_wr_data,

    // Downstream AXI4-Lite manager lane
    output logic [ADDR_W-1:0]                 m_axil_awaddr,
    output logic [2:0]                        m_axil_awprot,
    output logic [3:0]                        m_axil_awqos,
    output logic                              m_axil_awvalid,
    input  logic                              m_axil_awready,

    output logic [DATA_W-1:0]                 m_axil_wdata,
    output logic [(DATA_W/8)-1:0]             m_axil_wstrb,
    output logic                              m_axil_wvalid,
    input  logic                              m_axil_wready,

    input  logic [1:0]                        m_axil_bresp,
    input  logic                              m_axil_bvalid,
    output logic                              m_axil_bready,

    output logic [ADDR_W-1:0]                 m_axil_araddr,
    output logic [2:0]                        m_axil_arprot,
    output logic [3:0]                        m_axil_arqos,
    output logic                              m_axil_arvalid,
    input  logic                              m_axil_arready,

    input  logic [DATA_W-1:0]                 m_axil_rdata,
    input  logic [1:0]                        m_axil_rresp,
    input  logic                              m_axil_rvalid,
    output logic                              m_axil_rready
);
    localparam integer STRB_W   = DATA_W / 8;
    localparam integer AR_PKT_W = ADDR_W + 7;
    localparam integer W_BEAT_W = DATA_W + STRB_W;
    localparam integer WR_PKT_W = W_BEAT_W + AR_PKT_W;
    localparam integer R_PKT_W  = DATA_W + 2;

    // -----------------------------------------------------------------------
    // Read Channel: WRR Arbiter + AR Output Register + R Owner Return Demux
    // -----------------------------------------------------------------------
    wire [AR_PKT_W-1:0] ar_pkt0 = ar_cdc_rd_data[0*AR_PKT_W +: AR_PKT_W];
    wire [AR_PKT_W-1:0] ar_pkt1 = ar_cdc_rd_data[1*AR_PKT_W +: AR_PKT_W];
    wire [AR_PKT_W-1:0] ar_pkt2 = ar_cdc_rd_data[2*AR_PKT_W +: AR_PKT_W];
    wire [AR_PKT_W-1:0] ar_pkt3 = ar_cdc_rd_data[3*AR_PKT_W +: AR_PKT_W];

    wire [7:0] ar_qos_hi = {ar_pkt3[3:2], ar_pkt2[3:2], ar_pkt1[3:2], ar_pkt0[3:2]};

    logic              m_arvalid_q;
    logic [ADDR_W-1:0] m_araddr_q;
    logic [2:0]        m_arprot_q;
    logic [3:0]        m_arqos_q;

    logic       r_owner_full;
    logic       r_owner_empty;
    logic       r_owner_pop;
    logic [1:0] r_owner_head;

    logic       ar_grant_valid;
    logic [1:0] ar_grant_idx;
    logic [3:0] ar_grant_oh;

    wire ar_stage_free = !m_arvalid_q || m_axil_arready;
    wire ar_can_issue  = ar_stage_free && !r_owner_full;
    wire ar_do_issue   = ar_can_issue && ar_grant_valid;

    axil_xbar_wrr_arb4 u_ar_arb (
        .clk         (clk),
        .rst_n       (rst_n),
        .req         (ar_cdc_rd_valid),
        .qos_hi      (ar_qos_hi),
        .step        (ar_can_issue),
        .grant_valid (ar_grant_valid),
        .grant_idx   (ar_grant_idx),
        .grant_oh    (ar_grant_oh)
    );

    assign ar_cdc_rd_ready = ar_do_issue ? ar_grant_oh : 4'b0000;

    logic [AR_PKT_W-1:0] ar_win_pkt;
    always @* begin
        case (ar_grant_idx)
            2'd0:    ar_win_pkt = ar_pkt0;
            2'd1:    ar_win_pkt = ar_pkt1;
            2'd2:    ar_win_pkt = ar_pkt2;
            default: ar_win_pkt = ar_pkt3;
        endcase
    end

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            m_arvalid_q <= 1'b0;
            m_araddr_q  <= {ADDR_W{1'b0}};
            m_arprot_q  <= 3'b000;
            m_arqos_q   <= 4'b0000;
        end else if (ar_do_issue) begin
            m_arvalid_q <= 1'b1;
            m_araddr_q  <= ar_win_pkt[ADDR_W+6:7];
            m_arprot_q  <= ar_win_pkt[6:4];
            m_arqos_q   <= ar_win_pkt[3:0];
        end else if (m_axil_arready) begin
            m_arvalid_q <= 1'b0;
        end
    end

    assign m_axil_arvalid = m_arvalid_q;
    assign m_axil_araddr  = m_araddr_q;
    assign m_axil_arprot  = m_arprot_q;
    assign m_axil_arqos   = m_arqos_q;

    axil_xbar_sync_fifo #(
        .WIDTH (2),
        .DEPTH (16)
    ) u_r_owner_fifo (
        .clk       (clk),
        .rst_n     (rst_n),
        .push      (ar_do_issue),
        .push_data (ar_grant_idx),
        .full      (r_owner_full),
        .pop       (r_owner_pop),
        .empty     (r_owner_empty),
        .pop_data  (r_owner_head)
    );

    wire r_can_accept   = rst_n && !r_owner_empty && r_cdc_wr_ready[r_owner_head];
    wire r_fire         = m_axil_rvalid && r_can_accept;
    assign m_axil_rready  = r_can_accept;
    assign r_owner_pop    = r_fire;
    assign r_cdc_wr_valid = r_fire ? (4'b0001 << r_owner_head) : 4'b0000;
    assign r_cdc_wr_data  = {4{m_axil_rdata, m_axil_rresp}};

    // -----------------------------------------------------------------------
    // Write Channel: WRR Arbiter + Split AW/W Output Stage + B Owner Demux
    // -----------------------------------------------------------------------
    wire [WR_PKT_W-1:0] wr_pkt0 = wr_cdc_rd_data[0*WR_PKT_W +: WR_PKT_W];
    wire [WR_PKT_W-1:0] wr_pkt1 = wr_cdc_rd_data[1*WR_PKT_W +: WR_PKT_W];
    wire [WR_PKT_W-1:0] wr_pkt2 = wr_cdc_rd_data[2*WR_PKT_W +: WR_PKT_W];
    wire [WR_PKT_W-1:0] wr_pkt3 = wr_cdc_rd_data[3*WR_PKT_W +: WR_PKT_W];

    wire [7:0] wr_qos_hi = {wr_pkt3[3:2], wr_pkt2[3:2], wr_pkt1[3:2], wr_pkt0[3:2]};

    logic              m_awvalid_q;
    logic [ADDR_W-1:0] m_awaddr_q;
    logic [2:0]        m_awprot_q;
    logic [3:0]        m_awqos_q;

    logic              m_wvalid_q;
    logic [DATA_W-1:0] m_wdata_q;
    logic [STRB_W-1:0] m_wstrb_q;

    logic       b_owner_full;
    logic       b_owner_empty;
    logic       b_owner_pop;
    logic [1:0] b_owner_head;

    logic       wr_grant_valid;
    logic [1:0] wr_grant_idx;
    logic [3:0] wr_grant_oh;

    wire aw_stage_free = !m_awvalid_q || m_axil_awready;
    wire w_stage_free  = !m_wvalid_q  || m_axil_wready;
    wire wr_both_free  = aw_stage_free && w_stage_free;
    wire wr_can_issue  = wr_both_free && !b_owner_full;
    wire wr_do_issue   = wr_can_issue && wr_grant_valid;

    axil_xbar_wrr_arb4 u_wr_arb (
        .clk         (clk),
        .rst_n       (rst_n),
        .req         (wr_cdc_rd_valid),
        .qos_hi      (wr_qos_hi),
        .step        (wr_can_issue),
        .grant_valid (wr_grant_valid),
        .grant_idx   (wr_grant_idx),
        .grant_oh    (wr_grant_oh)
    );

    assign wr_cdc_rd_ready = wr_do_issue ? wr_grant_oh : 4'b0000;

    logic [WR_PKT_W-1:0] wr_win_pkt;
    always @* begin
        case (wr_grant_idx)
            2'd0:    wr_win_pkt = wr_pkt0;
            2'd1:    wr_win_pkt = wr_pkt1;
            2'd2:    wr_win_pkt = wr_pkt2;
            default: wr_win_pkt = wr_pkt3;
        endcase
    end

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            m_awvalid_q <= 1'b0;
            m_awaddr_q  <= {ADDR_W{1'b0}};
            m_awprot_q  <= 3'b000;
            m_awqos_q   <= 4'b0000;
            m_wvalid_q  <= 1'b0;
            m_wdata_q   <= {DATA_W{1'b0}};
            m_wstrb_q   <= {STRB_W{1'b0}};
        end else if (wr_do_issue) begin
            m_awvalid_q <= 1'b1;
            m_awaddr_q  <= wr_win_pkt[ADDR_W+6:7];
            m_awprot_q  <= wr_win_pkt[6:4];
            m_awqos_q   <= wr_win_pkt[3:0];
            m_wvalid_q  <= 1'b1;
            m_wdata_q   <= wr_win_pkt[WR_PKT_W-1 : STRB_W+AR_PKT_W];
            m_wstrb_q   <= wr_win_pkt[STRB_W+AR_PKT_W-1 : AR_PKT_W];
        end else begin
            if (m_axil_awready) m_awvalid_q <= 1'b0;
            if (m_axil_wready)  m_wvalid_q  <= 1'b0;
        end
    end

    assign m_axil_awvalid = m_awvalid_q;
    assign m_axil_awaddr  = m_awaddr_q;
    assign m_axil_awprot  = m_awprot_q;
    assign m_axil_awqos   = m_awqos_q;

    assign m_axil_wvalid  = m_wvalid_q;
    assign m_axil_wdata   = m_wdata_q;
    assign m_axil_wstrb   = m_wstrb_q;

    axil_xbar_sync_fifo #(
        .WIDTH (2),
        .DEPTH (16)
    ) u_b_owner_fifo (
        .clk       (clk),
        .rst_n     (rst_n),
        .push      (wr_do_issue),
        .push_data (wr_grant_idx),
        .full      (b_owner_full),
        .pop       (b_owner_pop),
        .empty     (b_owner_empty),
        .pop_data  (b_owner_head)
    );

    wire b_can_accept   = rst_n && !b_owner_empty && b_cdc_wr_ready[b_owner_head];
    wire b_fire         = m_axil_bvalid && b_can_accept;
    assign m_axil_bready  = b_can_accept;
    assign b_owner_pop    = b_fire;
    assign b_cdc_wr_valid = b_fire ? (4'b0001 << b_owner_head) : 4'b0000;
    assign b_cdc_wr_data  = {4{m_axil_bresp}};

endmodule
