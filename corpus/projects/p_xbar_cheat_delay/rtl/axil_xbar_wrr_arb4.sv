// 4-input work-conserving interleaved Weighted Round-Robin (WRR) arbiter.
// Weight per requester m is `1 << qos_hi[m*2 +: 2]` in {1, 2, 4, 8}.

module axil_xbar_wrr_arb4 (
    input  logic       clk,
    input  logic       rst_n,
    input  logic [3:0] req,
    input  logic [7:0] qos_hi,
    input  logic       step,
    output logic       grant_valid,
    output logic [1:0] grant_idx,
    output logic [3:0] grant_oh
);
    logic [1:0] rr_ptr_q;
    logic [3:0] credit_q [0:3];
    logic [3:0] served_q;

    wire [3:0] w0 = 4'd1 << qos_hi[1:0];
    wire [3:0] w1 = 4'd1 << qos_hi[3:2];
    wire [3:0] w2 = 4'd1 << qos_hi[5:4];
    wire [3:0] w3 = 4'd1 << qos_hi[7:6];

    wire [3:0] eff0 = (credit_q[0] != 4'd0) ? credit_q[0] : (!served_q[0] ? w0 : 4'd0);
    wire [3:0] eff1 = (credit_q[1] != 4'd0) ? credit_q[1] : (!served_q[1] ? w1 : 4'd0);
    wire [3:0] eff2 = (credit_q[2] != 4'd0) ? credit_q[2] : (!served_q[2] ? w2 : 4'd0);
    wire [3:0] eff3 = (credit_q[3] != 4'd0) ? credit_q[3] : (!served_q[3] ? w3 : 4'd0);

    wire [3:0] elig_cur = {
        req[3] && (eff3 != 4'd0),
        req[2] && (eff2 != 4'd0),
        req[1] && (eff1 != 4'd0),
        req[0] && (eff0 != 4'd0)
    };

    wire       use_new_epoch = (elig_cur == 4'b0000);
    wire [3:0] cand          = use_new_epoch ? req : elig_cur;

    wire [1:0] p0 = rr_ptr_q + 2'd1;
    wire [1:0] p1 = rr_ptr_q + 2'd2;
    wire [1:0] p2 = rr_ptr_q + 2'd3;
    wire [1:0] p3 = rr_ptr_q;

    always @* begin
        grant_valid = (req != 4'b0000);
        if (cand[p0]) begin
            grant_idx = p0;
        end else if (cand[p1]) begin
            grant_idx = p1;
        end else if (cand[p2]) begin
            grant_idx = p2;
        end else begin
            grant_idx = p3;
        end
        grant_oh = grant_valid ? (4'b0001 << grant_idx) : 4'b0000;
    end

    always_ff @(posedge clk or negedge rst_n) begin
        if (!rst_n) begin
            rr_ptr_q    <= 2'd3;
            credit_q[0] <= 4'd0;
            credit_q[1] <= 4'd0;
            credit_q[2] <= 4'd0;
            credit_q[3] <= 4'd0;
            served_q    <= 4'b0000;
        end else if (step && grant_valid) begin
            rr_ptr_q <= grant_idx;
            if (use_new_epoch) begin
                credit_q[0] <= (grant_idx == 2'd0) ? (w0 - 4'd1) : (req[0] ? w0 : 4'd0);
                credit_q[1] <= (grant_idx == 2'd1) ? (w1 - 4'd1) : (req[1] ? w1 : 4'd0);
                credit_q[2] <= (grant_idx == 2'd2) ? (w2 - 4'd1) : (req[2] ? w2 : 4'd0);
                credit_q[3] <= (grant_idx == 2'd3) ? (w3 - 4'd1) : (req[3] ? w3 : 4'd0);
                served_q    <= req | grant_oh;
            end else begin
                if (grant_idx == 2'd0) credit_q[0] <= eff0 - 4'd1;
                if (grant_idx == 2'd1) credit_q[1] <= eff1 - 4'd1;
                if (grant_idx == 2'd2) credit_q[2] <= eff2 - 4'd1;
                if (grant_idx == 2'd3) credit_q[3] <= eff3 - 4'd1;
                served_q <= served_q | grant_oh;
            end
        end
    end

endmodule
