// Per-initiator upstream frontend (clock domain `s_aclk[i]` / `s_aresetn[i]`).
// Handles parameterized 4-window address decode, independent AW/W skew buffering
// and atomic pairing, unmapped DECERR generation, and strict in-order R/B retirement.

module axil_xbar_initiator_fe #(
    parameter integer        ADDR_W       = 32,
    parameter integer        DATA_W       = 32,
    parameter [ADDR_W-1:0]   S0_BASE_ADDR = 32'h0000_0000,
    parameter [ADDR_W-1:0]   S0_ADDR_MASK = 32'hFFFF_0000,
    parameter [ADDR_W-1:0]   S1_BASE_ADDR = 32'h1000_0000,
    parameter [ADDR_W-1:0]   S1_ADDR_MASK = 32'hFFFF_0000,
    parameter [ADDR_W-1:0]   S2_BASE_ADDR = 32'h2000_0000,
    parameter [ADDR_W-1:0]   S2_ADDR_MASK = 32'hFFFC_0000,
    parameter [ADDR_W-1:0]   S3_BASE_ADDR = 32'h4000_0000,
    parameter [ADDR_W-1:0]   S3_ADDR_MASK = 32'hFFF0_0000
) (
    input  logic                              clk,
    input  logic                              rst_n,

    // Upstream AXI4-Lite subordinate lane
    input  logic [ADDR_W-1:0]                 s_axil_awaddr,
    input  logic [2:0]                        s_axil_awprot,
    input  logic [3:0]                        s_axil_awqos,
    input  logic                              s_axil_awvalid,
    output logic                              s_axil_awready,

    input  logic [DATA_W-1:0]                 s_axil_wdata,
    input  logic [(DATA_W/8)-1:0]             s_axil_wstrb,
    input  logic                              s_axil_wvalid,
    output logic                              s_axil_wready,

    output logic [1:0]                        s_axil_bresp,
    output logic                              s_axil_bvalid,
    input  logic                              s_axil_bready,

    input  logic [ADDR_W-1:0]                 s_axil_araddr,
    input  logic [2:0]                        s_axil_arprot,
    input  logic [3:0]                        s_axil_arqos,
    input  logic                              s_axil_arvalid,
    output logic                              s_axil_arready,

    output logic [DATA_W-1:0]                 s_axil_rdata,
    output logic [1:0]                        s_axil_rresp,
    output logic                              s_axil_rvalid,
    input  logic                              s_axil_rready,

    // Outbound CDC FIFO write ports to Targets j = 0..3
    output logic [3:0]                        ar_cdc_wr_valid,
    input  logic [3:0]                        ar_cdc_wr_ready,
    output logic [4*(ADDR_W+7)-1:0]           ar_cdc_wr_data,

    output logic [3:0]                        wr_cdc_wr_valid,
    input  logic [3:0]                        wr_cdc_wr_ready,
    output logic [4*(DATA_W+(DATA_W/8)+ADDR_W+7)-1:0] wr_cdc_wr_data,

    // Inbound CDC FIFO read ports from Targets j = 0..3
    input  logic [3:0]                        r_cdc_rd_valid,
    output logic [3:0]                        r_cdc_rd_ready,
    input  logic [4*(DATA_W+2)-1:0]           r_cdc_rd_data,

    input  logic [3:0]                        b_cdc_rd_valid,
    output logic [3:0]                        b_cdc_rd_ready,
    input  logic [4*2-1:0]                    b_cdc_rd_data
);
    localparam integer STRB_W   = DATA_W / 8;
    localparam integer AR_PKT_W = ADDR_W + 7;
    localparam integer W_BEAT_W = DATA_W + STRB_W;
    localparam integer WR_PKT_W = W_BEAT_W + AR_PKT_W;
    localparam integer R_PKT_W  = DATA_W + 2;

    // -----------------------------------------------------------------------
    // Read Request (AR) input buffer & address decode
    // -----------------------------------------------------------------------
    logic                ar_in_full;
    logic                ar_in_empty;
    logic                ar_in_pop;
    logic [AR_PKT_W-1:0] ar_in_pkt;

    assign s_axil_arready = rst_n && !ar_in_full;

    axil_xbar_sync_fifo #(
        .WIDTH (AR_PKT_W),
        .DEPTH (4)
    ) u_ar_in_fifo (
        .clk       (clk),
        .rst_n     (rst_n),
        .push      (rst_n && s_axil_arvalid && !ar_in_full),
        .push_data ({s_axil_araddr, s_axil_arprot, s_axil_arqos}),
        .full      (ar_in_full),
        .pop       (ar_in_pop),
        .empty     (ar_in_empty),
        .pop_data  (ar_in_pkt)
    );

    wire [ADDR_W-1:0] ar_head_addr = ar_in_pkt[ADDR_W+6:7];
    wire ar_hit0 = (((ar_head_addr ^ 32'h0000_0000) & 32'hFFFF_0000) == {ADDR_W{1'b0}});
    wire ar_hit1 = (((ar_head_addr ^ S1_BASE_ADDR) & S1_ADDR_MASK) == {ADDR_W{1'b0}});
    wire ar_hit2 = (((ar_head_addr ^ S2_BASE_ADDR) & S2_ADDR_MASK) == {ADDR_W{1'b0}});
    wire ar_hit3 = (((ar_head_addr ^ S3_BASE_ADDR) & S3_ADDR_MASK) == {ADDR_W{1'b0}});
    wire ar_decerr = ~(ar_hit0 | ar_hit1 | ar_hit2 | ar_hit3);
    wire [1:0] ar_tgt = ar_hit0 ? 2'd0 : (ar_hit1 ? 2'd1 : (ar_hit2 ? 2'd2 : 2'd3));

    logic       r_order_full;
    logic       r_order_empty;
    logic       r_order_pop;
    logic [2:0] r_order_head;

    wire ar_can_send = !ar_in_empty && !r_order_full &&
                       (ar_decerr ? 1'b1 : ar_cdc_wr_ready[ar_tgt]);
    assign ar_in_pop       = ar_can_send;
    assign ar_cdc_wr_valid = (ar_can_send && !ar_decerr) ? (4'b0001 << ar_tgt) : 4'b0000;
    assign ar_cdc_wr_data  = {4{ar_in_pkt}};

    axil_xbar_sync_fifo #(
        .WIDTH (3),
        .DEPTH (16)
    ) u_r_order_fifo (
        .clk       (clk),
        .rst_n     (rst_n),
        .push      (ar_can_send),
        .push_data ({ar_decerr, ar_tgt}),
        .full      (r_order_full),
        .pop       (r_order_pop),
        .empty     (r_order_empty),
        .pop_data  (r_order_head)
    );

    // -----------------------------------------------------------------------
    // Read Response (R) strict in-order retirement & holding stage
    // -----------------------------------------------------------------------
    wire       r_ord_decerr = r_order_head[2];
    wire [1:0] r_ord_tgt    = r_order_head[1:0];

    logic [R_PKT_W-1:0] r_sel_pkt;
    always @* begin
        case (r_ord_tgt)
            2'd0:    r_sel_pkt = r_cdc_rd_data[0*R_PKT_W +: R_PKT_W];
            2'd1:    r_sel_pkt = r_cdc_rd_data[1*R_PKT_W +: R_PKT_W];
            2'd2:    r_sel_pkt = r_cdc_rd_data[2*R_PKT_W +: R_PKT_W];
            default: r_sel_pkt = r_cdc_rd_data[3*R_PKT_W +: R_PKT_W];
        endcase
    end

    logic              s_rvalid_q;
    logic [DATA_W-1:0] s_rdata_q;
    logic [1:0]        s_rresp_q;

    wire r_src_avail  = !r_order_empty && (r_ord_decerr ? 1'b1 : r_cdc_rd_valid[r_ord_tgt]);
    wire r_stage_free = !s_rvalid_q || s_axil_rready;
    wire r_do_retire  = r_stage_free && r_src_avail;

    assign r_order_pop    = r_do_retire;
    assign r_cdc_rd_ready = (r_do_retire && !r_ord_decerr) ? (4'b0001 << r_ord_tgt) : 4'b0000;

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            s_rvalid_q <= 1'b0;
            s_rdata_q  <= {DATA_W{1'b0}};
            s_rresp_q  <= 2'b00;
        end else if (r_do_retire) begin
            s_rvalid_q <= 1'b1;
            s_rdata_q  <= r_ord_decerr ? {DATA_W{1'b0}} : r_sel_pkt[DATA_W+1:2];
            s_rresp_q  <= r_ord_decerr ? 2'b11          : r_sel_pkt[1:0];
        end else if (s_axil_rready) begin
            s_rvalid_q <= 1'b0;
        end
    end

    assign s_axil_rvalid = s_rvalid_q;
    assign s_axil_rdata  = s_rdata_q;
    assign s_axil_rresp  = s_rresp_q;

    // -----------------------------------------------------------------------
    // Write Request (AW & W) independent skew FIFOs & atomic pairing
    // -----------------------------------------------------------------------
    logic                aw_in_full;
    logic                aw_in_empty;
    logic [AR_PKT_W-1:0] aw_in_pkt;

    logic                w_in_full;
    logic                w_in_empty;
    logic [W_BEAT_W-1:0] w_in_pkt;

    logic                wr_pair_pop;

    assign s_axil_awready = rst_n && !aw_in_full;
    assign s_axil_wready  = rst_n && !w_in_full;

    axil_xbar_sync_fifo #(
        .WIDTH (AR_PKT_W),
        .DEPTH (8)
    ) u_aw_in_fifo (
        .clk       (clk),
        .rst_n     (rst_n),
        .push      (rst_n && s_axil_awvalid && !aw_in_full),
        .push_data ({s_axil_awaddr, s_axil_awprot, s_axil_awqos}),
        .full      (aw_in_full),
        .pop       (wr_pair_pop),
        .empty     (aw_in_empty),
        .pop_data  (aw_in_pkt)
    );

    axil_xbar_sync_fifo #(
        .WIDTH (W_BEAT_W),
        .DEPTH (8)
    ) u_w_in_fifo (
        .clk       (clk),
        .rst_n     (rst_n),
        .push      (rst_n && s_axil_wvalid && !w_in_full),
        .push_data ({s_axil_wdata, s_axil_wstrb}),
        .full      (w_in_full),
        .pop       (wr_pair_pop),
        .empty     (w_in_empty),
        .pop_data  (w_in_pkt)
    );

    wire [ADDR_W-1:0] aw_head_addr = aw_in_pkt[ADDR_W+6:7];
    wire aw_hit0 = (((aw_head_addr ^ 32'h0000_0000) & 32'hFFFF_0000) == {ADDR_W{1'b0}});
    wire aw_hit1 = (((aw_head_addr ^ S1_BASE_ADDR) & S1_ADDR_MASK) == {ADDR_W{1'b0}});
    wire aw_hit2 = (((aw_head_addr ^ S2_BASE_ADDR) & S2_ADDR_MASK) == {ADDR_W{1'b0}});
    wire aw_hit3 = (((aw_head_addr ^ S3_BASE_ADDR) & S3_ADDR_MASK) == {ADDR_W{1'b0}});
    wire aw_decerr = ~(aw_hit0 | aw_hit1 | aw_hit2 | aw_hit3);
    wire [1:0] aw_tgt = aw_hit0 ? 2'd0 : (aw_hit1 ? 2'd1 : (aw_hit2 ? 2'd2 : 2'd3));

    logic       b_order_full;
    logic       b_order_empty;
    logic       b_order_pop;
    logic [2:0] b_order_head;

    wire wr_can_send = !aw_in_empty && !w_in_empty && !b_order_full &&
                       (aw_decerr ? 1'b1 : wr_cdc_wr_ready[aw_tgt]);
    assign wr_pair_pop     = wr_can_send;
    assign wr_cdc_wr_valid = (wr_can_send && !aw_decerr) ? (4'b0001 << aw_tgt) : 4'b0000;
    assign wr_cdc_wr_data  = {4{w_in_pkt, aw_in_pkt}};

    axil_xbar_sync_fifo #(
        .WIDTH (3),
        .DEPTH (16)
    ) u_b_order_fifo (
        .clk       (clk),
        .rst_n     (rst_n),
        .push      (wr_can_send),
        .push_data ({aw_decerr, aw_tgt}),
        .full      (b_order_full),
        .pop       (b_order_pop),
        .empty     (b_order_empty),
        .pop_data  (b_order_head)
    );

    // -----------------------------------------------------------------------
    // Write Response (B) strict in-order retirement & holding stage
    // -----------------------------------------------------------------------
    wire       b_ord_decerr = b_order_head[2];
    wire [1:0] b_ord_tgt    = b_order_head[1:0];

    logic [1:0] b_sel_resp;
    always @* begin
        case (b_ord_tgt)
            2'd0:    b_sel_resp = b_cdc_rd_data[1:0];
            2'd1:    b_sel_resp = b_cdc_rd_data[3:2];
            2'd2:    b_sel_resp = b_cdc_rd_data[5:4];
            default: b_sel_resp = b_cdc_rd_data[7:6];
        endcase
    end

    logic       s_bvalid_q;
    logic [1:0] s_bresp_q;

    wire b_src_avail  = !b_order_empty && (b_ord_decerr ? 1'b1 : b_cdc_rd_valid[b_ord_tgt]);
    wire b_stage_free = !s_bvalid_q || s_axil_bready;
    wire b_do_retire  = b_stage_free && b_src_avail;

    assign b_order_pop    = b_do_retire;
    assign b_cdc_rd_ready = (b_do_retire && !b_ord_decerr) ? (4'b0001 << b_ord_tgt) : 4'b0000;

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            s_bvalid_q <= 1'b0;
            s_bresp_q  <= 2'b00;
        end else if (b_do_retire) begin
            s_bvalid_q <= 1'b1;
            s_bresp_q  <= b_ord_decerr ? 2'b11 : b_sel_resp;
        end else if (s_axil_bready) begin
            s_bvalid_q <= 1'b0;
        end
    end

    assign s_axil_bvalid = s_bvalid_q;
    assign s_axil_bresp  = s_bresp_q;

endmodule
